use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use futures::{Stream, StreamExt, stream};
use serde::Serialize;
use std::error::Error;
use std::time::Duration;
use tokio::time::timeout;

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(3);

/// Streams one JSON item per line, and an empty line whenever none is ready in
/// time. An error cuts the response short, since its status is already sent.
pub fn ndjson<T, E>(items: impl Stream<Item = Result<T, E>> + Send + 'static) -> Response
where
    T: Serialize,
    E: Error + Send + Sync + 'static,
{
    let lines = stream::unfold(Box::pin(items), |mut items| async move {
        let line = match timeout(KEEPALIVE_INTERVAL, items.next()).await {
            Err(_) => Ok("\n".to_string()),
            Ok(item) => json_line(item?),
        };
        Some((line, items))
    });
    (
        [(CONTENT_TYPE, "application/x-ndjson")],
        Body::from_stream(lines),
    )
        .into_response()
}

fn json_line<T, E>(item: Result<T, E>) -> Result<String, Box<dyn Error + Send + Sync>>
where
    T: Serialize,
    E: Error + Send + Sync + 'static,
{
    let item = item.inspect_err(|e| tracing::error!("ndjson response cut short: {e}"))?;
    Ok(serde_json::to_string(&item)? + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    async fn body(
        items: impl Stream<Item = io::Result<u32>> + Send + 'static,
    ) -> Result<String, axum::Error> {
        let bytes = axum::body::to_bytes(ndjson(items).into_body(), usize::MAX).await?;
        Ok(String::from_utf8(bytes.to_vec()).expect("utf-8"))
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_line_goes_out_while_the_next_item_is_not_ready() {
        let items = stream::once(async {
            tokio::time::sleep(KEEPALIVE_INTERVAL * 2 + Duration::from_secs(1)).await;
            Ok(7)
        });

        assert_eq!(body(items).await.expect("whole body"), "\n\n7\n");
    }

    #[tokio::test]
    async fn an_error_cuts_the_body_short() {
        let items = stream::iter([Ok(1), Err(io::Error::other("query failed")), Ok(2)]);

        assert!(body(items).await.is_err());
    }
}
