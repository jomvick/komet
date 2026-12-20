import React, { useEffect, useState } from "react";
import { Platform, StyleSheet, View } from "react-native";
import { StatusBar } from "expo-status-bar";
import * as SecureStore from "expo-secure-store";
import ConnectScreen, { type ConnectionConfig } from "./src/screens/ConnectScreen";
import SessionsScreen from "./src/screens/SessionsScreen";
import ChatScreen from "./src/screens/ChatScreen";
import { KometClient } from "./src/lib/komet/client";
import type { Chat, Space } from "./src/lib/komet/types";

const STORE_KEY = "komet.connection";

interface StoredConfig extends ConnectionConfig {}

export default function App() {
  const [client, setClient] = useState<KometClient | null>(null);
  const [config, setConfig] = useState<ConnectionConfig | null>(null);
  const [activeChat, setActiveChat] = useState<Chat | null>(null);
  const [spaces, setSpaces] = useState<Space[]>([]);
  const [booted, setBooted] = useState(false);
  const [stored, setStored] = useState<Partial<ConnectionConfig>>({});

  useEffect(() => {
    (async () => {
      try {
        if (Platform.OS === "web") return;
        const raw = await SecureStore.getItemAsync(STORE_KEY);
        if (raw) setStored(JSON.parse(raw) as StoredConfig);
      } finally {
        setBooted(true);
      }
    })();
  }, []);

  const persist = (c: ConnectionConfig) => {
    setConfig(c);
    if (Platform.OS !== "web") {
      void SecureStore.setItemAsync(STORE_KEY, JSON.stringify(c)).catch(() => {});
    }
  };

  const disconnect = () => {
    client?.close();
    setClient(null);
    setConfig(null);
    setActiveChat(null);
    setSpaces([]);
  };

  if (!booted) return <View style={styles.root} />;

  if (!client || !config) {
    return (
      <View style={styles.root}>
        <StatusBar style="light" />
        <ConnectScreen
          initial={stored}
          onConnected={(c, cfg) => {
            persist(cfg);
            setClient(c);
          }}
        />
      </View>
    );
  }

  const activeSpace = activeChat?.spaceId ? spaces.find((s) => s.id === activeChat.spaceId) : undefined;

  return (
    <View style={styles.root}>
      <StatusBar style="light" />
      {activeChat ? (
        <ChatScreen
          key={activeChat.id}
          client={client}
          chat={activeChat}
          space={activeSpace}
          onBack={() => setActiveChat(null)}
        />
      ) : (
        <SessionsScreenWithSpaces
          client={client}
          config={config}
          onSpaces={setSpaces}
          onOpenChat={setActiveChat}
          onDisconnect={disconnect}
        />
      )}
    </View>
  );
}

/** SessionsScreen plus a spaces subscription so ChatScreen can resolve cwd. */
function SessionsScreenWithSpaces({
  client,
  config,
  onSpaces,
  onOpenChat,
  onDisconnect,
}: {
  client: KometClient;
  config: ConnectionConfig;
  onSpaces: (spaces: Space[]) => void;
  onOpenChat: (chat: Chat) => void;
  onDisconnect: () => void;
}) {
  useEffect(() => {
    const w = client.watchSpaces(onSpaces);
    return () => w.cancel();
  }, [client, onSpaces]);
  return (
    <SessionsScreen
      client={client}
      config={config}
      onOpenChat={onOpenChat}
      onDisconnect={onDisconnect}
    />
  );
}

const styles = StyleSheet.create({
  root: { flex: 1, backgroundColor: "#0e0f13" },
});
