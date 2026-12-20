import React, { useEffect, useMemo, useRef, useState } from "react";
import {
  ActivityIndicator,
  FlatList,
  KeyboardAvoidingView,
  Platform,
  StyleSheet,
  Text,
  TextInput,
  TouchableOpacity,
  View,
} from "react-native";
import Transcript from "../components/Transcript";
import type { KometClient } from "../lib/komet/client";
import type {
  Chat,
  PermissionChoice,
  RunRequest,
  Session,
  SessionMessageEntry,
  SessionStatus,
  Space,
  UserInputAnswer,
} from "../lib/komet/types";
import { uuid } from "../lib/format";

interface Props {
  client: KometClient;
  chat: Chat;
  space?: Space;
  onBack: () => void;
}

const STATUS_LABEL: Record<SessionStatus, string> = {
  idle: "",
  working: "Working…",
  awaitingInput: "Awaiting input",
  errored: "Errored",
};

export default function ChatScreen({ client, chat, space, onBack }: Props) {
  const [messages, setMessages] = useState<SessionMessageEntry[]>([]);
  const [sessions, setSessions] = useState<Session[]>([]);
  const [draft, setDraft] = useState("");
  const [sending, setSending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const listRef = useRef<FlatList<SessionMessageEntry>>(null);

  const session = sessions.find((s) => s.chatId === chat.id);
  const status: SessionStatus = session?.status ?? "idle";
  const working = status === "working";

  useEffect(() => {
    const watches = [
      client.watchDocMessages(chat.id, setMessages, chat.deviceId),
      client.watchSessions(setSessions),
    ];
    return () => {
      for (const w of watches) w.cancel();
    };
  }, [client, chat.id, chat.deviceId]);

  const reversed = useMemo(() => [...messages].reverse(), [messages]);

  const buildRunRequest = (prompt: string): RunRequest => ({
    prompt,
    harness: chat.config?.harness ?? null,
    model: chat.config?.model ?? null,
    reasoning: chat.config?.reasoning ?? null,
    modelOptions: chat.config?.modelOptions ?? {},
    cwd: chat.cwd ?? space?.path ?? "~",
    sandbox: chat.config?.sandbox ?? "workspace-write",
    autoApprove: false,
    resume: null,
    useMcp: true,
  });

  const send = async () => {
    const prompt = draft.trim();
    if (!prompt || sending) return;
    setSending(true);
    setError(null);
    try {
      if (working) {
        await client.queueCommand(
          chat.id,
          { kind: "steer", prompt, messageId: uuid() },
          chat.deviceId,
        );
      } else {
        await client.queueCommand(
          chat.id,
          { kind: "run", request: buildRunRequest(prompt), messageId: uuid() },
          chat.deviceId,
        );
      }
      setDraft("");
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setSending(false);
    }
  };

  const interrupt = async () => {
    try {
      await client.queueCommand(chat.id, { kind: "interrupt" }, chat.deviceId);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  const permit = async (requestId: string, choice: PermissionChoice) => {
    try {
      await client.queueCommand(
        chat.id,
        { kind: "permit", requestId, decision: { requestId, choice } },
        chat.deviceId,
      );
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  const answerInput = async (requestId: string, answers: UserInputAnswer[]) => {
    try {
      await client.queueCommand(chat.id, { kind: "respondInput", requestId, answers }, chat.deviceId);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  return (
    <KeyboardAvoidingView
      style={styles.root}
      behavior={Platform.OS === "ios" ? "padding" : undefined}
      keyboardVerticalOffset={Platform.OS === "ios" ? 90 : 0}
    >
      <View style={styles.header}>
        <TouchableOpacity onPress={onBack} hitSlop={12} style={styles.back}>
          <Text style={styles.backText}>‹ Chats</Text>
        </TouchableOpacity>
        <View style={styles.headerCenter}>
          <Text style={styles.title} numberOfLines={1}>
            {chat.title?.trim() || "Untitled chat"}
          </Text>
          <Text style={styles.subtitle} numberOfLines={1}>
            {chat.config?.harness ?? "agent"}
            {chat.branch ? ` · ${chat.branch}` : ""}
            {space ? ` · ${space.name ?? space.path.split("/").pop()}` : ""}
          </Text>
        </View>
        <View style={styles.headerRight}>
          {working ? (
            <TouchableOpacity style={styles.stopBtn} onPress={interrupt}>
              <Text style={styles.stopText}>■</Text>
            </TouchableOpacity>
          ) : null}
          {status !== "idle" ? (
            <Text style={status === "errored" ? styles.statusErr : styles.statusWork}>
              {STATUS_LABEL[status]}
            </Text>
          ) : null}
        </View>
      </View>

      <FlatList
        ref={listRef}
        style={styles.list}
        data={reversed}
        inverted
        keyExtractor={(m) => m.id}
        renderItem={({ item }) => (
          <Transcript entry={item} onPermit={permit} onAnswerInput={answerInput} />
        )}
        contentContainerStyle={styles.listContent}
        onContentSizeChange={() => listRef.current?.scrollToOffset({ offset: 0, animated: false })}
        ListEmptyComponent={
          <View style={styles.empty}>
            <Text style={styles.emptyText}>No messages yet — say something.</Text>
          </View>
        }
      />

      {error ? <Text style={styles.error}>{error}</Text> : null}

      <View style={styles.composer}>
        <TextInput
          style={styles.input}
          value={draft}
          onChangeText={setDraft}
          placeholder={working ? "Steer the agent…" : "Message the agent…"}
          placeholderTextColor="#5b606c"
          multiline
          maxLength={8000}
        />
        <TouchableOpacity
          style={[styles.sendBtn, (!draft.trim() || sending) && styles.sendBtnDisabled]}
          onPress={send}
          disabled={!draft.trim() || sending}
        >
          {sending ? <ActivityIndicator color="#fff" size="small" /> : <Text style={styles.sendText}>↑</Text>}
        </TouchableOpacity>
      </View>
    </KeyboardAvoidingView>
  );
}

const styles = StyleSheet.create({
  root: { flex: 1, backgroundColor: "#0e0f13" },
  header: {
    flexDirection: "row",
    alignItems: "center",
    paddingHorizontal: 8,
    paddingTop: 52,
    paddingBottom: 10,
    borderBottomWidth: StyleSheet.hairlineWidth,
    borderBottomColor: "#262932",
    gap: 8,
  },
  back: { paddingHorizontal: 8, paddingVertical: 6 },
  backText: { color: "#4f7cff", fontSize: 16, fontWeight: "600" },
  headerCenter: { flex: 1, alignItems: "center" },
  title: { color: "#fff", fontSize: 15, fontWeight: "700" },
  subtitle: { color: "#6b7080", fontSize: 11, marginTop: 1 },
  headerRight: { flexDirection: "row", alignItems: "center", gap: 8, paddingRight: 8, minWidth: 60, justifyContent: "flex-end" },
  stopBtn: {
    backgroundColor: "#5c2f35",
    borderRadius: 8,
    paddingHorizontal: 10,
    paddingVertical: 6,
  },
  stopText: { color: "#ffd9dc", fontSize: 12, fontWeight: "700" },
  statusWork: { color: "#4f7cff", fontSize: 11, fontWeight: "600" },
  statusErr: { color: "#ff6b6b", fontSize: 11, fontWeight: "600" },
  list: { flex: 1 },
  listContent: { paddingVertical: 12 },
  empty: { alignItems: "center", marginTop: 80 },
  emptyText: { color: "#5b606c", fontSize: 14 },
  error: { color: "#ff8a8a", fontSize: 12, textAlign: "center", paddingHorizontal: 16, paddingBottom: 4 },
  composer: {
    flexDirection: "row",
    alignItems: "flex-end",
    paddingHorizontal: 12,
    paddingVertical: 10,
    gap: 8,
    borderTopWidth: StyleSheet.hairlineWidth,
    borderTopColor: "#262932",
  },
  input: {
    flex: 1,
    backgroundColor: "#171a21",
    borderRadius: 18,
    borderWidth: 1,
    borderColor: "#2a2d36",
    color: "#fff",
    fontSize: 15,
    paddingHorizontal: 14,
    paddingTop: 10,
    paddingBottom: 10,
    maxHeight: 140,
  },
  sendBtn: {
    width: 40,
    height: 40,
    borderRadius: 20,
    backgroundColor: "#4f7cff",
    alignItems: "center",
    justifyContent: "center",
  },
  sendBtnDisabled: { opacity: 0.4 },
  sendText: { color: "#fff", fontSize: 18, fontWeight: "700" },
});
