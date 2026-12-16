import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { HttpClient, HttpError } from './http';

function jsonResponse(body: unknown, ok = true, status = 200): Response {
  return {
    ok,
    status,
    statusText: ok ? 'OK' : 'Error',
    json: () => Promise.resolve(body),
  } as Response;
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('HttpClient.get', () => {
  it('returns parsed JSON on a successful GET', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(jsonResponse({ hello: 'world' })),
    );
    const client = new HttpClient('https://api.test');

    const result = await client.get<{ hello: string }>('/things');

    expect(result).toEqual({ hello: 'world' });
    expect(fetch).toHaveBeenCalledWith(
      'https://api.test/things',
      expect.objectContaining({ signal: expect.any(AbortSignal) }),
    );
  });

  it('rejects with HttpError carrying the status on a 400', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(jsonResponse(null, false, 400)),
    );
    const client = new HttpClient('https://api.test');

    await expect(client.get('/things')).rejects.toBeInstanceOf(HttpError);
    await expect(client.get('/things')).rejects.toMatchObject(
      expect.objectContaining({ name: 'HttpError', status: 400 }),
    );
  });

  it('rejects with HttpError carrying the status on a 500', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(jsonResponse(null, false, 500)),
    );
    const client = new HttpClient('https://api.test');

    await expect(client.get('/things')).rejects.toMatchObject(
      expect.objectContaining({ name: 'HttpError', status: 500 }),
    );
  });

  it('aborts the request when the caller-supplied signal aborts', async () => {
    const controller = new AbortController();
    vi.stubGlobal(
      'fetch',
      vi.fn((_url: string, init?: RequestInit) => {
        return new Promise((_resolve, reject) => {
          init?.signal?.addEventListener('abort', () => {
            reject(new DOMException('aborted', 'AbortError'));
          });
        });
      }),
    );
    const client = new HttpClient('https://api.test');

    const promise = client.get('/things', { signal: controller.signal });
    controller.abort();

    await expect(promise).rejects.toThrow();
  });

  describe('timeout', () => {
    beforeEach(() => {
      vi.useFakeTimers();
    });

    afterEach(() => {
      vi.useRealTimers();
    });

    it('rejects once the timeout elapses on a request that never settles', async () => {
      vi.stubGlobal(
        'fetch',
        vi.fn((_url: string, init?: RequestInit) => {
          return new Promise((_resolve, reject) => {
            init?.signal?.addEventListener('abort', () => {
              reject(new DOMException('aborted', 'TimeoutError'));
            });
          });
        }),
      );
      const client = new HttpClient('https://api.test', 1_000);

      const promise = client.get('/things');
      const assertion = expect(promise).rejects.toThrow();
      await vi.advanceTimersByTimeAsync(1_000);

      await assertion;
    });
  });
});

describe('HttpClient.getJsonLines', () => {
  /** A response whose body the test feeds by hand. */
  function stubStream() {
    let body!: ReadableStreamDefaultController<Uint8Array>;
    const encoder = new TextEncoder();
    vi.stubGlobal(
      'fetch',
      vi.fn((_url: string, init?: RequestInit) => {
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            body = controller;
            init?.signal?.addEventListener('abort', () =>
              controller.error(init.signal?.reason),
            );
          },
        });
        return Promise.resolve(new Response(stream));
      }),
    );
    return {
      send: (text: string) => body.enqueue(encoder.encode(text)),
      sendBytes: (bytes: Uint8Array) => body.enqueue(bytes),
      end: () => body.close(),
    };
  }

  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('hands over each line as it completes, wherever the reads split it', async () => {
    const stream = stubStream();
    const lines: unknown[] = [];
    const client = new HttpClient('https://api.test');

    const done = client.getJsonLines('/lines', (line) => lines.push(line));
    await vi.advanceTimersByTimeAsync(0);
    stream.send('{"n":1}\n{"n"');
    await vi.advanceTimersByTimeAsync(0);
    expect(lines).toEqual([{ n: 1 }]);

    const rest = new TextEncoder().encode(':"é"}\n');
    stream.sendBytes(rest.slice(0, 3));
    stream.sendBytes(rest.slice(3));
    stream.end();
    await done;
    expect(lines).toEqual([{ n: 1 }, { n: 'é' }]);
  });

  it('outlives its timeout while anything arrives, even an empty line', async () => {
    const stream = stubStream();
    const lines: unknown[] = [];
    const client = new HttpClient('https://api.test', 1_000);

    const done = client.getJsonLines('/lines', (line) => lines.push(line));
    for (let i = 0; i < 3; i++) {
      await vi.advanceTimersByTimeAsync(900);
      stream.send('\n');
    }
    await vi.advanceTimersByTimeAsync(900);
    stream.send('1\n');
    stream.end();
    await done;

    expect(lines).toEqual([1]);
  });

  it('rejects once nothing arrives for the whole timeout', async () => {
    const stream = stubStream();
    const client = new HttpClient('https://api.test', 1_000);

    const done = client.getJsonLines('/lines', () => {});
    const assertion = expect(done).rejects.toMatchObject({
      name: 'TimeoutError',
    });
    await vi.advanceTimersByTimeAsync(0);
    stream.send('1\n');
    await vi.advanceTimersByTimeAsync(1_000);

    await assertion;
  });

  it('rejects with HttpError carrying the status on a 400', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(new Response(null, { status: 400 })),
    );
    const client = new HttpClient('https://api.test');

    await expect(client.getJsonLines('/lines', () => {})).rejects.toMatchObject(
      {
        name: 'HttpError',
        status: 400,
      },
    );
  });
});
