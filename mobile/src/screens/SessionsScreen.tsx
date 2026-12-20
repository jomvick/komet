import React, { useEffect, useMemo, useRef, useState } from "react";
import {
  ActivityIndicator,
  Alert,
  FlatList,
  StyleSheet,
  Text,
  TouchableOpacity,
  View,
} from "react-native";
import type { KometClient, LinkState } from "../lib/komet/client";
import type { Chat, ChatConfig, Device, HarnessId, Session, SessionStatus, Space } from "../lib/komet/types";
import { relativeTime, spaceDisplayName, uuid } from "../lib/format";
import type { ConnectionConfig } from "./ConnectScreen";

interface Props {
  client: KometClient;
  config: ConnectionConfig;
  onOpenChat: (chat: Chat) => void;
  onDisconnect: () => void;
}

interface SpaceGroup {
  key: string;
  title: string;
  space?: Space;
  chats: Chat[];
}

const STATUS_COLOR: Record<SessionStatus, string> = {
  idle: "#3a3d46",
  working: "#4f7cff",
  awaitingInput: "#e8b04b",
  errored: "#ff6b6b",
};

export default function SessionsScreen({ client, config, onOpenChat, onDisconnect }: Props) {
  const [chats, setChats] = useState<Chat[]>([]);
  const [spaces, setSpaces] = useState<Space[]>([]);
  const [devices, setDevices] = useState<Device[]>([]);
  const [sessions, setSessions] = useState<Session[]>([]);
  const [link, setLink] = useState<LinkState>(client.state);
  const [creating, setCreating] = useState<string | null>(null);
  const watches = useRef<{ cancel(): void }[]>([]);

  useEffect(() => {
    const off = client.onState(setLink);
    watches.current = [
      client.watchChats(setChats),
      client.watchSpaces(setSpaces),
      client.watchDevices(setDevices),
      client.watchSessions(setSessions),
    ];
    return () => {
      off();
      for (const w of watches.current) w.cancel();
    };
  }, [client]);

  const spaceById = useMemo(() => new Map(spaces.map((s) => [s.id, s])), [spaces]);
  const sessionByChat = useMemo(() => new Map(sessions.map((s) => [s.chatId, s])), [sessions]);
  const deviceName = useMemo(() => new Map(devices.map((d) => [d.id, d.name])), [devices]);

  const groups = useMemo<SpaceGroup[]>(() => {
    const visible = chats.filter((c) => !c.archived);
    const bySpace = new Map<string, Chat[]>();
    for (const chat of visible) {
      const key = chat.spaceId && spaceById.has(chat.spaceId) ? chat.spaceId : "__none__";
      const list = bySpace.get(key) ?? [];
      list.push(chat);
      bySpace.set(key, list);
    }
    const sortChats = (a: Chat, b: Chat) => {
      if (!!a.pinned !== !!b.pinned) return a.pinned ? -1 : 1;
      return (b.lastMessageAt ?? "").localeCompare(a.lastMessageAt ?? "");
    };
    const result: SpaceGroup[] = [];
    for (const space of spaces) {
      const list = bySpace.get(space.id);
      if (list?.length) {
        result.push({ key: space.id, title: spaceDisplayName(space), space, chats: list.sort(sortChats) });
        bySpace.delete(space.id);
      }
    }
    const leftover = bySpace.get("__none__");
    if (leftover?.length) {
      result.push({ key: "__none__", title: "No project", chats: leftover.sort(sortChats) });
    }
    // Spaces without chats still get a group so "+" can create one.
    for (const space of spaces) {
      if (!result.some((g) => g.key === space.id)) {
        result.push({ key: space.id, title: spaceDisplayName(space), space, chats: [] });
      }
    }
    return result;
  }, [chats, spaces, spaceById]);

  const pickHarness = async (): Promise<HarnessId> => {
    try {
      const list = (await client.listHarnesses()) as { id?: HarnessId; enabled?: boolean }[];
      const enabled = list.find((h) => h.enabled !== false && h.id);
      if (enabled?.id) return enabled.id;
    } catch {
      /* fall through to default */
    }
    return "mock";
  };

  const newChat = async (space?: Space) => {
    if (creating) return;
    setCreating(space?.id ?? "__none__");
    try {
      const harness = await pickHarness();
      const chatId = uuid();
      const chatConfig: ChatConfig = {
        harness,
        model: null,
        reasoning: null,
        modelOptions: {},
        sandbox: "workspace-write",
        mcpServerIds: [],
      };
      await client.mutate({
        op: "createChat",
        chatId,
        spaceId: space?.id ?? null,
        deviceId: space ? null : config.deviceId,
        config: chatConfig,
      });
      // The chat row arrives via WatchChats; open it optimistically is not
      // possible without the row — find it once the watch emits.
      const opened = await waitForChat(client, chatId, 10_000);
      if (opened) onOpenChat(opened);
    } catch (err) {
      Alert.alert("Could not create chat", err instanceof Error ? err.message : String(err));
    } finally {
      setCreating(null);
    }
  };

  const openChat = (chat: Chat) => {
    client.mutate({ op: "markChatSeen", chatId: chat.id, at: Date.now() }).catch(() => {});
    onOpenChat(chat);
  };

  const linkLabel =
    link === "online" ? "online" : link === "connecting" ? "connecting…" : link === "host-offline" ? "host offline" : "offline";

  return (
    <View style={styles.root}>
      <View style={styles.header}>
        <View>
          <Text style={styles.title}>Komet</Text>
          <Text style={styles.link}>
            <Text style={link === "online" ? styles.linkOn : styles.linkOff}>{linkLabel}</Text>
            {"  ·  "}
            {config.deviceId.slice(0, 8)}
          </Text>
        </View>
        <View style={styles.headerActions}>
          <TouchableOpacity style={styles.newButton} onPress={() => newChat(undefined)} disabled={creating !== null}>
            {creating === "__none__" ? <ActivityIndicator color="#fff" size="small" /> : <Text style={styles.newButtonText}>＋ Chat</Text>}
          </TouchableOpacity>
          <TouchableOpacity onPress={onDisconnect} style={styles.disconnect}>
            <Text style={styles.disconnectText}>Disconnect</Text>
          </TouchableOpacity>
        </View>
      </View>

      <FlatList
        data={groups}
        keyExtractor={(g) => g.key}
        contentContainerStyle={styles.list}
        renderItem={({ item: group }) => (
          <View style={styles.group}>
            <View style={styles.groupHeader}>
              <Text style={styles.groupTitle} numberOfLines={1}>
                {group.space?.logo ? `${group.space.logo} ` : ""}
                {group.title}
                <Text style={styles.groupPath}>  {group.space?.path ?? ""}</Text>
              </Text>
              <TouchableOpacity
                style={styles.addSpace}
                onPress={() => newChat(group.space)}
                disabled={creating !== null}
                hitSlop={8}
              >
                {creating === group.key ? (
                  <ActivityIndicator color="#9aa0ab" size="small" />
                ) : (
                  <Text style={styles.addSpaceText}>＋</Text>
                )}
              </TouchableOpacity>
            </View>
            {group.chats.length === 0 ? (
              <Text style={styles.emptyGroup}>No chats yet</Text>
            ) : (
              group.chats.map((chat) => (
                <ChatRow
                  key={chat.id}
                  chat={chat}
                  session={sessionByChat.get(chat.id)}
                  deviceLabel={deviceName.get(chat.deviceId) ?? chat.deviceId.slice(0, 8)}
                  onPress={() => openChat(chat)}
                />
              ))
            )}
          </View>
        )}
      />
    </View>
  );
}

function ChatRow({
  chat,
  session,
  deviceLabel,
  onPress,
}: {
  chat: Chat;
  session?: Session;
  deviceLabel: string;
  onPress: () => void;
}) {
  const status: SessionStatus = session?.status ?? "idle";
  const unseen =
    chat.lastMessageAt != null &&
    (chat.lastSeenAt == null || Date.parse(chat.lastMessageAt) > Date.parse(chat.lastSeenAt));
  const title = chat.title?.trim() || "Untitled chat";
  return (
    <TouchableOpacity style={styles.chatRow} onPress={onPress}>
      <View style={[styles.dot, { backgroundColor: STATUS_COLOR[status] }]} />
      <View style={styles.chatBody}>
        <View style={styles.chatTopLine}>
          <Text style={[styles.chatTitle, unseen && styles.chatTitleUnseen]} numberOfLines={1}>
            {title}
          </Text>
          <Text style={styles.chatTime}>{relativeTime(chat.lastMessageAt)}</Text>
        </View>
        <Text style={styles.chatPreview} numberOfLines={1}>
          {chat.lastMessagePreview?.trim() || chat.branch || "No messages yet"}
        </Text>
        <Text style={styles.chatMeta} numberOfLines={1}>
          {chat.config?.harness ?? "agent"}
          {chat.branch ? ` · ${chat.branch}` : ""} · {deviceLabel}
        </Text>
      </View>
    </TouchableOpacity>
  );
}

async function waitForChat(client: KometClient, chatId: string, timeoutMs: number): Promise<Chat | null> {
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      handle.cancel();
      resolve(null);
    }, timeoutMs);
    const handle = client.watchChats((list) => {
      const found = list.find((c) => c.id === chatId);
      if (found) {
        clearTimeout(timer);
        handle.cancel();
        resolve(found);
      }
    });
  });
}

const styles = StyleSheet.create({
  root: { flex: 1, backgroundColor: "#0e0f13" },
  header: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingHorizontal: 16,
    paddingTop: 56,
    paddingBottom: 12,
    borderBottomWidth: StyleSheet.hairlineWidth,
    borderBottomColor: "#262932",
  },
  title: { color: "#fff", fontSize: 24, fontWeight: "700" },
  link: { fontSize: 12, marginTop: 2 },
  linkOn: { color: "#5ad08a" },
  linkOff: { color: "#ff8a8a" },
  headerActions: { flexDirection: "row", alignItems: "center", gap: 12 },
  newButton: {
    backgroundColor: "#4f7cff",
    borderRadius: 8,
    paddingHorizontal: 12,
    paddingVertical: 8,
  },
  newButtonText: { color: "#fff", fontWeight: "600", fontSize: 13 },
  disconnect: { paddingVertical: 8 },
  disconnectText: { color: "#9aa0ab", fontSize: 13 },
  list: { paddingBottom: 40 },
  group: { marginTop: 8 },
  groupHeader: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingHorizontal: 16,
    paddingVertical: 8,
  },
  groupTitle: { color: "#c7cad1", fontSize: 13, fontWeight: "700", flexShrink: 1 },
  groupPath: { color: "#5b606c", fontWeight: "400" },
  addSpace: { padding: 4 },
  addSpaceText: { color: "#9aa0ab", fontSize: 18, fontWeight: "600" },
  emptyGroup: { color: "#4a4e59", fontSize: 13, paddingHorizontal: 32, paddingVertical: 6 },
  chatRow: {
    flexDirection: "row",
    alignItems: "flex-start",
    paddingHorizontal: 16,
    paddingVertical: 10,
    gap: 12,
  },
  dot: { width: 9, height: 9, borderRadius: 5, marginTop: 5 },
  chatBody: { flex: 1 },
  chatTopLine: { flexDirection: "row", justifyContent: "space-between", gap: 8 },
  chatTitle: { color: "#e8eaf0", fontSize: 15, fontWeight: "600", flexShrink: 1 },
  chatTitleUnseen: { color: "#fff", fontWeight: "700" },
  chatTime: { color: "#5b606c", fontSize: 12 },
  chatPreview: { color: "#9aa0ab", fontSize: 13, marginTop: 2 },
  chatMeta: { color: "#5b606c", fontSize: 11, marginTop: 3 },
});
