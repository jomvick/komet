/**
 * Device-room frame codec — byte-identical to `komet-rpc`'s
 * `encode_device_frame` / `decode_device_frame`:
 *
 *   uleb128(header_len) ‖ UTF-8 JSON header ‖ payload
 *
 * Header shape `{s, k, to?, from?}`; absent routing keys are omitted, not null.
 * Client → host frames carry `{s: "rpc", k: "rpc"}`; the relay stamps `from`.
 * Host → client frames arrive as `{s, k}` (the relay strips `to`/`from`).
 */

export interface DeviceFrameHeader {
  s: string;
  k: string;
  to?: string;
  from?: string;
}

export const RPC_KIND = "rpc";
export const RELAY_KIND = " relay";

export function encodeDeviceFrame(header: DeviceFrameHeader, payload: Uint8Array): Uint8Array {
  const json = new TextEncoder().encode(JSON.stringify(header));
  const out = new Uint8Array(5 + json.length + payload.length);
  let n = json.length;
  let offset = 0;
  for (;;) {
    let byte = n & 0x7f;
    n >>>= 7;
    if (n !== 0) byte |= 0x80;
    out[offset++] = byte;
    if (n === 0) break;
  }
  out.set(json, offset);
  out.set(payload, offset + json.length);
  return out.subarray(0, offset + json.length + payload.length);
}

export function decodeDeviceFrame(bytes: Uint8Array): { header: DeviceFrameHeader; payload: Uint8Array } {
  let offset = 0;
  let len = 0;
  let shift = 0;
  for (;;) {
    if (offset >= bytes.length) throw new Error("device frame: truncated uleb128");
    const byte = bytes[offset++];
    if (shift >= 32) throw new Error("device frame: uleb128 overflow");
    len |= (byte & 0x7f) << shift;
    if ((byte & 0x80) === 0) break;
    shift += 7;
  }
  const headerEnd = offset + len;
  if (headerEnd > bytes.length) throw new Error("device frame: truncated header");
  const header = JSON.parse(new TextDecoder().decode(bytes.subarray(offset, headerEnd))) as DeviceFrameHeader;
  return { header, payload: bytes.subarray(headerEnd) };
}

/** Extract the error code from a relay control payload (`{"error": code}`). */
export function relayErrorCode(payload: Uint8Array): string | undefined {
  try {
    const parsed = JSON.parse(new TextDecoder().decode(payload)) as { error?: string };
    return typeof parsed.error === "string" ? parsed.error : undefined;
  } catch {
    return undefined;
  }
}

/** Build the device-room WebSocket URL from an http(s) edge base URL. */
export function deviceRoomWsUrl(edgeUrl: string, deviceId: string, connId: string, token: string): string {
  const trimmed = edgeUrl.trim().replace(/\/+$/, "");
  let wsBase: string;
  const m = trimmed.match(/^([a-zA-Z][a-zA-Z0-9+.-]*):\/\/(.*)$/);
  if (m && m[1].toLowerCase() === "https") wsBase = `wss://${m[2]}`;
  else if (m && m[1].toLowerCase() === "http") wsBase = `ws://${m[2]}`;
  else wsBase = trimmed;
  return `${wsBase}/device/${encodeURIComponent(deviceId)}/ws?role=client&connId=${encodeURIComponent(connId)}&token=${encodeURIComponent(token)}`;
}
