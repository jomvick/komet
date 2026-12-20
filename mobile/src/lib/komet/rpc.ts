/**
 * RPC client — ndjson JSON envelopes over a string-frame transport, matching
 * `komet-rpc`'s `RpcClient`:
 *
 * - client → server: `{id, method, params}` to invoke, `{id, cancel: true}` to stop a stream
 * - server → client: `{id, ok}` / `{id, err}` for unary calls,
 *   `{id, item}`* then `{id, done: true}` (or `{id, err}`) for streams
 */

export interface ClientFrame {
  id: number;
  method?: string;
  params?: unknown;
  cancel?: boolean;
}

interface ServerFrame {
  id: number;
  ok?: unknown;
  err?: string;
  item?: unknown;
  done?: boolean;
}

export class RpcError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "RpcError";
  }
}

export class RpcClosedError extends RpcError {
  constructor() {
    super("connection closed");
    this.name = "RpcClosedError";
  }
}

type Pending =
  | { kind: "call"; resolve: (v: unknown) => void; reject: (e: Error) => void }
  | { kind: "stream"; push: (item: unknown) => void; end: (err?: Error) => void };

export class RpcClient {
  private nextId = 1;
  private pending = new Map<number, Pending>();
  private closed = false;

  /** `send` carries one serialized client frame; resolves false when the transport is gone. */
  constructor(private send: (frame: string) => boolean) {}

  call<T = unknown>(method: string, params?: unknown): Promise<T> {
    if (this.closed) return Promise.reject(new RpcClosedError());
    const id = this.nextId++;
    return new Promise<T>((resolve, reject) => {
      this.pending.set(id, {
        kind: "call",
        resolve: (v) => resolve(v as T),
        reject,
      });
      const frame: ClientFrame = { id, method, params: params ?? null };
      if (!this.send(JSON.stringify(frame))) {
        this.pending.delete(id);
        reject(new RpcClosedError());
      }
    });
  }

  /** Subscribe to a streaming method; the async iterator ends on `done` or transport close. */
  subscribe<T = unknown>(method: string, params?: unknown): AsyncIterable<T> & { cancel(): void } {
    const id = this.nextId++;
    const queue: T[] = [];
    let notify: (() => void) | null = null;
    let finished = false;
    let failure: Error | null = null;

    const finish = (err?: Error) => {
      if (finished) return;
      finished = true;
      failure = err ?? null;
      notify?.();
    };

    this.pending.set(id, {
      kind: "stream",
      push: (item) => {
        queue.push(item as T);
        notify?.();
      },
      end: finish,
    });

    if (this.closed || !this.send(JSON.stringify({ id, method, params: params ?? null } satisfies ClientFrame))) {
      finish(new RpcClosedError());
    }

    const iterable = {
      cancel: () => {
        if (this.pending.delete(id)) {
          this.send(JSON.stringify({ id, cancel: true } satisfies ClientFrame));
        }
        finish();
      },
      [Symbol.asyncIterator]: () => ({
        next: async (): Promise<IteratorResult<T>> => {
          for (;;) {
            if (queue.length > 0) return { value: queue.shift() as T, done: false };
            if (failure) throw failure;
            if (finished) return { value: undefined as never, done: true };
            await new Promise<void>((resolve) => {
              notify = resolve;
            });
            notify = null;
          }
        },
      }),
    } as AsyncIterable<T> & { cancel(): void };
    return iterable;
  }

  /** Feed one inbound payload (may hold several ndjson lines). */
  receive(payload: string): void {
    for (const line of payload.split("\n")) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      let frame: ServerFrame;
      try {
        frame = JSON.parse(trimmed) as ServerFrame;
      } catch {
        continue;
      }
      const pending = this.pending.get(frame.id);
      if (!pending) continue;
      if (frame.err !== undefined) {
        this.pending.delete(frame.id);
        if (pending.kind === "call") pending.reject(new RpcError(frame.err));
        else pending.end(new RpcError(frame.err));
        continue;
      }
      if (pending.kind === "call") {
        this.pending.delete(frame.id);
        pending.resolve(frame.ok);
        continue;
      }
      if (frame.item !== undefined) pending.push(frame.item);
      if (frame.done) {
        this.pending.delete(frame.id);
        pending.end();
      }
    }
  }

  /** Drop every pending call/stream; in-flight work fails with RpcClosedError. */
  close(): void {
    if (this.closed) return;
    this.closed = true;
    const err = new RpcClosedError();
    for (const [id, pending] of this.pending) {
      this.pending.delete(id);
      if (pending.kind === "call") pending.reject(err);
      else pending.end(err);
    }
  }
}
