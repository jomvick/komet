/**
 * Wire types for the Komet RPC surface — mirrors `komet-proto` entities and
 * `komet-doc` session shapes (serde `camelCase`). Fields are typed loosely where
 * the mobile UI doesn't consume them yet.
 */

export type HarnessId =
  | "claude-code" | "codex" | "cursor" | "devin" | "grok" | "hermes" | "pi"
  | "opencode" | "cline" | "qoder" | "antigravity" | "muse" | "copilot"
  | "custom-acp" | "mock";

export type SandboxLevel = "read-only" | "workspace-write" | "danger-full-access";

export interface Device {
  id: string;
  name: string;
  platform: string;
  lastSeenAt?: string | null;
  createdAt?: string | null;
  version?: string | null;
}

export interface Space {
  id: string;
  deviceId: string;
  path: string;
  name?: string | null;
  logo?: string | null;
  gitDetected: boolean;
  createdAt: string;
}

export interface ChatConfig {
  harness: HarnessId;
  model?: string | null;
  reasoning?: string | null;
  modelOptions?: Record<string, unknown>;
  sandbox: SandboxLevel;
  mcpServerIds?: string[];
}

export interface Chat {
  id: string;
  deviceId: string;
  title?: string | null;
  archived: boolean;
  pinned?: boolean;
  cwd?: string | null;
  branch?: string | null;
  spaceId?: string | null;
  config?: ChatConfig | null;
  lastMessagePreview?: string | null;
  lastMessageAt?: string | null;
  createdAt: string;
  lastSeenAt?: string | null;
  roomGen?: number | null;
}

export type SessionStatus = "idle" | "working" | "awaitingInput" | "errored";

export interface Session {
  chatId: string;
  deviceId: string;
  status: SessionStatus;
  startedAt?: string | null;
  updatedAt: string;
}

export type MessageRole = "user" | "assistant" | "system";

export type MessageStatus =
  | { kind?: string; [k: string]: unknown }
  | string;

export interface SessionMessageEntry {
  id: string;
  role: MessageRole;
  parts: MessagePart[];
  createdAt: number;
  deviceId: string;
  status?: unknown;
  continuationOf?: string | null;
}

export type MessagePart =
  | { kind: "text"; id: string; text: string }
  | {
      kind: "tool";
      id: string;
      call: ToolCall;
      isError?: boolean;
      resolved?: boolean;
      output?: string | null;
      outputBytes?: number | null;
      diffStats?: unknown;
      subagentStatus?: unknown;
      subagentDurationMs?: number | null;
      subagentToolCount?: number | null;
    }
  | {
      kind: "input";
      id: string;
      requestId: string;
      questions: UserInputQuestion[];
      resolved?: boolean;
      responses?: InputResponse[];
      source?: "native" | "elicitation" | "permissionShaped";
    }
  | {
      kind: "permission";
      id: string;
      requestId: string;
      permissionKind: PermissionKind;
      summary: string;
      choices: PermissionChoice[];
      actions?: AgentPermissionAction[];
      resolved?: boolean;
      decision?: PermissionChoice | null;
      decidedBy?: string | null;
      decidedAt?: number | null;
      expiresAt?: number | null;
    }
  | { kind: "switch"; id: string; from: string; to: string; [k: string]: unknown }
  | { kind: "error"; id: string; message: string; errorKind?: string; detail?: string | null; retryable?: boolean }
  | { kind: "compaction"; id: string; compactionId: string; status: string; [k: string]: unknown }
  | { kind: "other"; id: string; [k: string]: unknown };

export type ToolCall =
  | { kind: "exec"; command: string }
  | { kind: "readFile"; path: string }
  | { kind: "writeFile"; path: string; content?: string }
  | { kind: "editFile"; path: string; oldString?: string; newString?: string }
  | { kind: "applyPatch"; path?: string }
  | { kind: "search"; pattern: string; path?: string }
  | { kind: "glob"; pattern: string }
  | { kind: "webFetch"; url: string; prompt?: string }
  | { kind: "webSearch"; query: string }
  | { kind: "todo"; items?: unknown[] }
  | { kind: "mcp"; server: string; tool: string; input?: unknown }
  | { kind: "unknown"; name: string; input?: unknown };

export interface UserInputQuestion {
  id: string;
  header: string;
  question: string;
  options: string[];
  multiSelect?: boolean;
  optionDescriptions?: string[];
  allowFreeText?: boolean;
  secret?: boolean;
  default?: string | null;
}

export interface InputResponse {
  questionId?: string;
  labels?: string[];
  freeText?: string | null;
  [k: string]: unknown;
}

export type PermissionKind =
  | { kind: "tool"; name: string }
  | { kind: "command"; cmdline: string }
  | { kind: "fileWrite"; path: string };

export type Scope = "chat" | "repo" | { pattern: string };

export type PermissionChoice =
  | { type: "allow" }
  | { type: "allowAlways"; scope: Scope }
  | { type: "deny" };

export interface AgentPermissionAction {
  id: string;
  label?: string;
  [k: string]: unknown;
}

// ---- Commands (SessionCommandPayload, serde tag "kind") ----

export interface RunRequest {
  prompt: string;
  harness?: HarnessId | null;
  model?: string | null;
  reasoning?: string | null;
  modelOptions?: Record<string, unknown>;
  cwd: string;
  sandbox: SandboxLevel;
  autoApprove?: boolean;
  resume?: string | null;
  attachments?: string[];
  useMcp?: boolean;
}

export type SessionCommand =
  | { kind: "run"; request: RunRequest; messageId: string }
  | { kind: "steer"; prompt: string; messageId?: string | null }
  | { kind: "interrupt" }
  | { kind: "respondInput"; requestId: string; answers: UserInputAnswer[] }
  | { kind: "permit"; requestId: string; decision: PermissionDecision }
  | { kind: "edit"; messageId: string; newMessageId: string; request: RunRequest };

export interface UserInputAnswer {
  questionId: string;
  labels?: string[];
  freeText?: string | null;
}

export interface PermissionDecision {
  requestId: string;
  choice: PermissionChoice;
  selectedActionId?: string | null;
  updatedPermissions?: unknown;
}

// ---- RPC methods ----

export const M = {
  ListHarnesses: "ListHarnesses",
  ListModels: "ListModels",
  QueueCommand: "QueueCommand",
  WatchDocMessages: "WatchDocMessages",
  WatchChats: "WatchChats",
  WatchDevices: "WatchDevices",
  WatchSessions: "WatchSessions",
  WatchSpaces: "WatchSpaces",
  WatchReasoning: "WatchReasoning",
  Mutate: "Mutate",
  LocalDevice: "LocalDevice",
  EngineInfo: "EngineInfo",
} as const;

export type MutateOp =
  | { op: "createChat"; chatId: string; spaceId?: string | null; deviceId?: string | null; config?: ChatConfig | null; branch?: string | null; cwd?: string | null }
  | { op: "createSpace"; spaceId: string; deviceId: string; path: string; name?: string | null; gitDetected?: boolean }
  | { op: "renameSpace"; spaceId: string; name?: string | null }
  | { op: "setSpaceLogo"; spaceId: string; logo?: string | null }
  | { op: "deleteSpace"; spaceId: string }
  | { op: "renameChat"; chatId: string; title: string }
  | { op: "setChatBranch"; chatId: string; branch: string }
  | { op: "setChatCwd"; chatId: string; cwd: string }
  | { op: "setChatActivity"; chatId: string; lastMessageAt?: number | null; createdAt?: number | null }
  | { op: "setChatHost"; chatId: string; deviceId: string }
  | { op: "setChatArchived"; chatId: string; archived: boolean }
  | { op: "setChatPinned"; chatId: string; pinned: boolean }
  | { op: "setChatConfig"; chatId: string; config: ChatConfig }
  | { op: "deleteChat"; chatId: string }
  | { op: "renameDevice"; deviceId: string; name: string }
  | { op: "markChatSeen"; chatId: string; at?: number };

// ---- Transcript delta frames (WatchDocMessages payload) ----
// Port of `komet-doc`'s `transcript_delta.rs`: each stream item is either a
// full `reset` or a `delta` of upserts/appends/removes against the previous
// state. `applyTranscriptFrame` folds one frame into the entry list.

export interface TranscriptUpsert {
  after: string | null;
  entry: SessionMessageEntry;
}

export interface TextAppend {
  entry: string;
  part: string;
  text: string;
  len: number;
}

export type TranscriptFrame =
  | { reset: SessionMessageEntry[] }
  | {
      upsert?: TranscriptUpsert[];
      append?: TextAppend[];
      remove?: string[];
      count?: number;
    };

export class TranscriptDesyncError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "TranscriptDesyncError";
  }
}

/** Fold one frame into `current`; returns a new array (never mutates input). */
export function applyTranscriptFrame(
  current: SessionMessageEntry[],
  frame: TranscriptFrame,
): SessionMessageEntry[] {
  if ("reset" in frame && Array.isArray(frame.reset)) {
    return frame.reset;
  }
  const delta = frame as Exclude<TranscriptFrame, { reset: SessionMessageEntry[] }>;
  const removed = new Set(delta.remove ?? []);
  let next = current.filter((e) => !removed.has(e.id));

  for (const { after, entry } of delta.upsert ?? []) {
    next = next.filter((e) => e.id !== entry.id);
    let at = 0;
    if (after != null) {
      const anchor = next.findIndex((e) => e.id === after);
      if (anchor === -1) throw new TranscriptDesyncError(`missing anchor ${after}`);
      at = anchor + 1;
    }
    next = [...next.slice(0, at), entry, ...next.slice(at)];
  }

  for (const a of delta.append ?? []) {
    let found = false;
    next = next.map((e) => {
      if (e.id !== a.entry || found) return e;
      const partIdx = e.parts.findIndex((p) => p.id === a.part && p.kind === "text");
      if (partIdx === -1) return e;
      found = true;
      const part = e.parts[partIdx] as Extract<MessagePart, { kind: "text" }>;
      const parts = [...e.parts];
      parts[partIdx] = { ...part, text: part.text + a.text };
      return { ...e, parts };
    });
    if (!found) throw new TranscriptDesyncError(`missing append ${a.entry}#${a.part}`);
  }

  return next;
}
