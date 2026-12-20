/**
 * KometClient — high-level facade over the device-room relay.
 *
 * One WS to `komet-sync-server`'s `/device/{id}/ws?role=client`; RPC frames inside
 * binary device frames. Automatically redials with backoff and re-issues every
 * active `watch` subscription on reconnect, so list/transcript views heal
 * themselves when the phone's radio or the host engine blips.
 */

import { deviceRoomWsUrl } from "./frames";
import { RpcClient, RpcClosedError } from "./rpc";
import { DeviceTransport, type TransportState } from "./transport";
import {
  applyTranscriptFrame,
  M,
  type Chat,
  type Device,
  type HarnessId,
  type MutateOp,
  type Session,
  type SessionCommand,
  type SessionMessageEntry,
  type Space,
  type TranscriptFrame,
} from "./types";

export interface KometConnectionConfig {
  /** http(s) or ws(s) base URL of the komet-sync-server, e.g. `https://sync.example.com`. */
  edgeUrl: string;
  /** Shared bearer token (`KOMET_SYNC_TOKEN` on the server). */
  token: string;
  /** The engine's device id (host side of the device room). */
  deviceId: string;
  /** Optional stable client id; a random one is minted per process. */
  connId?: string;
}

export type LinkState = TransportState | "host-offline";

export interface WatchHandle {
  cancel(): void;
}

interface ActiveWatch {
  method: string;
  params: unknown;
  handler: (item: unknown) => void;
  pump?: Promise<void>;
}

const RECONNECT_BASE_MS = 2_000;
const RECONNECT_MAX_MS = 30_000;
const PROBE_INTERVAL_MS = 10_000;

export class KometClient {
  private transport: DeviceTransport | null = null;
  private rpc: RpcClient | null = null;
  private watches = new Map<number, ActiveWatch>();
  private nextWatchId = 1;
  private reconnectAttempt = 0;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private probeTimer: ReturnType<typeof setTimeout> | null = null;
  private stateListeners = new Set<(state: LinkState) => void>();
  private linkState: LinkState = "offline";
  private closed = false;

  private constructor(private config: KometConnectionConfig) {}

  static connect(config: KometConnectionConfig): KometClient {
    const client = new KometClient(config);
    client.start();
    return client;
  }

  get state(): LinkState {
    return this.linkState;
  }

  onState(listener: (state: LinkState) => void): () => void {
    this.stateListeners.add(listener);
    listener(this.linkState);
    return () => this.stateListeners.delete(listener);
  }

  private setState(state: LinkState): void {
    if (this.linkState === state) return;
    this.linkState = state;
    for (const listener of this.stateListeners) listener(state);
  }

  private start(): void {
    const connId = this.config.connId ?? `mobile-${Math.random().toString(36).slice(2)}-${Date.now().toString(36)}`;
    const url = deviceRoomWsUrl(this.config.edgeUrl, this.config.deviceId, connId, this.config.token);
    this.transport = new DeviceTransport(url, {
      onState: (state) => {
        if (state === "online") this.onTransportOnline();
        else if (state === "offline") this.onTransportOffline();
        else this.setState("connecting");
      },
      onRpcPayload: (payload: string) => this.rpc?.receive(payload),
      onRelayError: (code) => {
        // The room has no live host path. The socket stays up (the relay
        // bounces each frame with host_offline), so probe until it returns.
        this.rpc?.close();
        this.rpc = null;
        this.setState("host-offline");
        this.scheduleProbe();
        void code;
      },
      onSocketError: () => {},
    });
    this.transport.connect();
  }

  private onTransportOnline(): void {
    this.reconnectAttempt = 0;
    this.rpc = new RpcClient((frame) => this.transport?.sendFrame(frame) ?? false);
    this.setState("online");
    this.resubscribeAll();
  }

  private onTransportOffline(): void {
    if (this.probeTimer) {
      clearTimeout(this.probeTimer);
      this.probeTimer = null;
    }
    this.rpc?.close();
    this.rpc = null;
    if (!this.closed) {
      this.setState("connecting");
      this.scheduleReconnect();
    } else {
      this.setState("offline");
    }
  }

  private scheduleReconnect(): void {
    if (this.closed || this.reconnectTimer) return;
    const delay = Math.min(RECONNECT_MAX_MS, RECONNECT_BASE_MS * 2 ** this.reconnectAttempt);
    this.reconnectAttempt += 1;
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      if (!this.closed) this.transport?.connect();
    }, delay);
  }

  /**
   * While the socket is up but the host is gone, re-issue the watches on a
   * timer — each attempt either bounces `host_offline` again or starts
   * streaming once the engine rejoins the room.
   */
  private scheduleProbe(): void {
    if (this.closed || this.probeTimer || !this.transport?.isOpen) return;
    this.probeTimer = setTimeout(() => {
      this.probeTimer = null;
      if (this.closed || !this.transport?.isOpen) return;
      this.rpc = new RpcClient((frame) => this.transport?.sendFrame(frame) ?? false);
      this.setState("online");
      this.resubscribeAll();
    }, PROBE_INTERVAL_MS);
  }

  private resubscribeAll(): void {
    for (const [id, watch] of this.watches) {
      watch.pump = undefined;
      this.pumpWatch(id);
    }
  }

  private pumpWatch(id: number): void {
    const watch = this.watches.get(id);
    const rpc = this.rpc;
    if (!watch || !rpc) return;
    const stream = rpc.subscribe(watch.method, watch.params ?? null);
    watch.pump = (async () => {
      try {
        for await (const item of stream) {
          if (this.watches.get(id) !== watch) return;
          watch.handler(item);
        }
      } catch (err) {
        if (err instanceof RpcClosedError) return;
        watch.handler({ __kometStreamError: String(err) });
      }
    })();
  }

  /** Unary RPC call; rejects when the link is not online. */
  async call<T = unknown>(method: string, params?: unknown): Promise<T> {
    const rpc = this.rpc;
    if (!rpc) throw new RpcClosedError();
    // `targetDeviceId` routing params are passed through verbatim by callers.
    return rpc.call<T>(method, params);
  }

  /** Streaming RPC with automatic re-subscription across reconnects. */
  watch<T = unknown>(method: string, params: unknown, handler: (item: T) => void): WatchHandle {
    const id = this.nextWatchId++;
    const watch: ActiveWatch = {
      method,
      params,
      handler: (item) => handler(item as T),
    };
    this.watches.set(id, watch);
    if (this.rpc) this.pumpWatch(id);
    return {
      cancel: () => {
        this.watches.delete(id);
      },
    };
  }

  close(): void {
    this.closed = true;
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    if (this.probeTimer) {
      clearTimeout(this.probeTimer);
      this.probeTimer = null;
    }
    this.watches.clear();
    this.rpc?.close();
    this.rpc = null;
    this.transport?.close();
    this.transport = null;
    this.setState("offline");
  }

  // ---- Typed surface ----

  watchChats(handler: (chats: Chat[]) => void, targetDeviceId?: string): WatchHandle {
    return this.watch<Chat[]>(M.WatchChats, targetDeviceId ? { targetDeviceId } : {}, handler);
  }

  watchSpaces(handler: (spaces: Space[]) => void): WatchHandle {
    return this.watch<Space[]>(M.WatchSpaces, {}, handler);
  }

  watchDevices(handler: (devices: Device[]) => void): WatchHandle {
    return this.watch<Device[]>(M.WatchDevices, {}, handler);
  }

  watchSessions(handler: (sessions: Session[]) => void): WatchHandle {
    return this.watch<Session[]>(M.WatchSessions, {}, handler);
  }

  watchDocMessages(
    chatId: string,
    handler: (messages: SessionMessageEntry[]) => void,
    targetDeviceId?: string,
  ): WatchHandle {
    const params: Record<string, unknown> = { chatId };
    if (targetDeviceId) params.targetDeviceId = targetDeviceId;
    // The stream emits TranscriptFrames (reset/delta); fold them locally and
    // hand callers the joined entry list. A desync re-subscribes for a reset.
    let entries: SessionMessageEntry[] = [];
    let cancelled = false;
    let inner: WatchHandle | null = null;
    let retryTimer: ReturnType<typeof setTimeout> | null = null;

    const attach = () => {
      if (cancelled) return;
      inner = this.watch<TranscriptFrame>(M.WatchDocMessages, params, (frame) => {
        try {
          entries = applyTranscriptFrame(entries, frame);
        } catch {
          entries = [];
          inner?.cancel();
          inner = null;
          retryTimer = setTimeout(attach, 500);
          return;
        }
        handler(entries);
      });
    };
    attach();

    return {
      cancel: () => {
        cancelled = true;
        if (retryTimer) clearTimeout(retryTimer);
        inner?.cancel();
      },
    };
  }

  queueCommand(
    chatId: string,
    command: SessionCommand,
    targetDeviceId?: string,
  ): Promise<{ commandId: string }> {
    const params: Record<string, unknown> = { chatId, command };
    if (targetDeviceId) params.targetDeviceId = targetDeviceId;
    return this.call(M.QueueCommand, params);
  }

  mutate(op: MutateOp): Promise<unknown> {
    return this.call(M.Mutate, op);
  }

  listHarnesses(targetDeviceId?: string): Promise<HarnessDescriptorLite[]> {
    return this.call(M.ListHarnesses, targetDeviceId ? { targetDeviceId } : {});
  }

  listModels(harness: HarnessId, targetDeviceId?: string): Promise<unknown[]> {
    const params: Record<string, unknown> = { harness };
    if (targetDeviceId) params.targetDeviceId = targetDeviceId;
    return this.call(M.ListModels, params);
  }

  localDevice(): Promise<{ deviceId: string }> {
    return this.call(M.LocalDevice, {});
  }

  engineInfo(): Promise<{ deviceId: string; workspaceScope?: string }> {
    return this.call(M.EngineInfo, {});
  }
}

export interface HarnessDescriptorLite {
  id: HarnessId;
  name?: string;
  [k: string]: unknown;
}
