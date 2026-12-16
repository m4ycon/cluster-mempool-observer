const DEFAULT_TIMEOUT_MS = 10_000;

export interface HttpClientGetOptions {
  signal?: AbortSignal;
}

/** Thrown on a non-OK response; carries the status so callers can distinguish 4xx from 5xx. */
export class HttpError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = 'HttpError';
    this.status = status;
  }
}

/** Thin fetch wrapper centralizing base URL, timeout and cancellation. */
export class HttpClient {
  private readonly baseUrl: string;
  private readonly timeoutMs: number;

  constructor(baseUrl: string, timeoutMs = DEFAULT_TIMEOUT_MS) {
    this.baseUrl = baseUrl;
    this.timeoutMs = timeoutMs;
  }

  async get<T>(path: string, opts?: HttpClientGetOptions): Promise<T> {
    const timeoutSignal = AbortSignal.timeout(this.timeoutMs);
    const signal = opts?.signal
      ? AbortSignal.any([opts.signal, timeoutSignal])
      : timeoutSignal;

    const res = await this.fetchOk(path, signal);
    return (await res.json()) as T;
  }

  /**
   * Hands each item of a newline-delimited JSON response to `onItem` as it
   * arrives. The timeout bounds the silence between reads, not the response.
   */
  async getJsonLines<T>(
    path: string,
    onItem: (item: T) => void,
    opts?: HttpClientGetOptions,
  ): Promise<void> {
    const stop = new AbortController();
    const onSilence = () =>
      stop.abort(new DOMException(`GET ${path} went silent`, 'TimeoutError'));
    let silenceTimer = setTimeout(onSilence, this.timeoutMs);
    const signal = opts?.signal
      ? AbortSignal.any([opts.signal, stop.signal])
      : stop.signal;

    try {
      const res = await this.fetchOk(path, signal);
      if (!res.body) return;
      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let pending = '';
      for (;;) {
        const { done, value } = await reader.read();
        if (done) return;
        clearTimeout(silenceTimer);
        silenceTimer = setTimeout(onSilence, this.timeoutMs);

        const lines = (pending + decoder.decode(value, { stream: true })).split(
          '\n',
        );
        pending = lines.pop() ?? '';
        for (const line of lines) {
          // An empty line only says the server is still working.
          if (line !== '') onItem(JSON.parse(line) as T);
        }
      }
    } finally {
      clearTimeout(silenceTimer);
      stop.abort();
    }
  }

  private async fetchOk(path: string, signal: AbortSignal): Promise<Response> {
    const res = await fetch(`${this.baseUrl}${path}`, { signal });
    if (!res.ok) {
      throw new HttpError(
        res.status,
        `GET ${path} failed: ${res.status} ${res.statusText}`,
      );
    }
    return res;
  }
}

export const httpClient = new HttpClient(import.meta.env.VITE_API_BASE_URL);
