/**
 * Device-room WebSocket transport.
 *
 * Mirrors `DeviceLink::connect` + the shared transport pump:
 * - outbound RPC text frames ride as binary device frames `{s:"rpc",k:"rpc"}`;
 * - inbound binary frames are decoded; `k === "rpc"` payloads go to the RPC layer,
 *   `k === " relay"` frames are relay control messages (link down);
 * - a text `"ping"` keepalive is sent every 15s; inbound text (`"pong"`) is ignored.
 *
 * The transport owns no reconnect policy — `KometClient` re-dials and re-subscribes.
 */

import { decodeDeviceFrame, encodeDeviceFrame, relayErrorCode, RPC_KIND, RELAY_KIND } from "./frames";

const PING_INTERVAL_MS = 15_000;

export type TransportState = "connecting" | "online" | "offline";

export interface TransportEvents {
  onState?: (state: TransportState) => void;
  /** One decoded RPC payload (UTF-8 text, possibly several ndjson lines). */
  onRpcPayload?: (payload: string) => void;
  /** Relay control frame (`{"error": code}`) — host_offline / host_closed / client_gone / client_closed. */
  onRelayError?: (code: string) => void;
  onSocketError?: (message: string) => void;
}

export class DeviceTransport {
  private ws: WebSocket | null = null;
  private pingTimer: ReturnType<typeof setInterval> | null = null;
  private state: TransportState = "offline";

  constructor(private url: string, private events: TransportEvents = {}) {}

  get isOpen(): boolean {
    return this.ws !== null && this.state === "online";
  }

  connect(): void {
    if (this.ws) return;
    this.setState("connecting");
    const ws = new WebSocket(this.url);
    ws.binaryType = "arraybuffer";
    this.ws = ws;

    ws.onopen = () => {
      this.setState("online");
      this.pingTimer = setInterval(() => {
        try {
          ws.send("ping");
        } catch {
          /* socket already gone */
        }
      }, PING_INTERVAL_MS);
    };

    ws.onmessage = (event: MessageEvent) => {
      const data = event.data;
      if (typeof data === "string") return; // "pong" keepalive replies
      const bytes =
        data instanceof ArrayBuffer
          ? new Uint8Array(data)
          : new Uint8Array(data as ArrayBufferLike);
      let decoded;
      try {
        decoded = decodeDeviceFrame(bytes);
      } catch {
        return;
      }
      const { header, payload } = decoded;
      if (header.k === RELAY_KIND) {
        this.events.onRelayError?.(relayErrorCode(payload) ?? "relay error");
        return;
      }
      if (header.k === RPC_KIND) {
        this.events.onRpcPayload?.(new TextDecoder().decode(payload));
      }
    };

    ws.onclose = () => {
      this.teardown();
      this.setState("offline");
    };

    ws.onerror = () => {
      this.events.onSocketError?.("websocket error");
    };
  }

  close(): void {
    this.teardown();
    try {
      this.ws?.close();
    } catch {
      /* ignore */
    }
    this.ws = null;
    this.setState("offline");
  }

  /** Send one serialized RPC client frame as a binary device frame. */
  sendFrame(text: string): boolean {
    if (!this.isOpen || !this.ws) return false;
    try {
      this.ws.send(encodeDeviceFrame({ s: RPC_KIND, k: RPC_KIND }, new TextEncoder().encode(text)));
      return true;
    } catch {
      return false;
    }
  }

  private teardown(): void {
    if (this.pingTimer) {
      clearInterval(this.pingTimer);
      this.pingTimer = null;
    }
    this.ws = null;
  }

  private setState(state: TransportState): void {
    if (this.state === state) return;
    this.state = state;
    this.events.onState?.(state);
  }
}
