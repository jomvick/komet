import React, { useState } from "react";
import {
  ActivityIndicator,
  KeyboardAvoidingView,
  Platform,
  ScrollView,
  StyleSheet,
  Text,
  TextInput,
  TouchableOpacity,
  View,
} from "react-native";
import { KometClient, type LinkState } from "../lib/komet/client";

export interface ConnectionConfig {
  edgeUrl: string;
  token: string;
  deviceId: string;
}

const PROBE_TIMEOUT_MS = 12_000;

interface Props {
  initial?: Partial<ConnectionConfig>;
  onConnected: (client: KometClient, config: ConnectionConfig) => void;
}

export default function ConnectScreen({ initial, onConnected }: Props) {
  const [edgeUrl, setEdgeUrl] = useState(initial?.edgeUrl ?? "");
  const [token, setToken] = useState(initial?.token ?? "");
  const [deviceId, setDeviceId] = useState(initial?.deviceId ?? "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [linkHint, setLinkHint] = useState<string | null>(null);

  const connect = async () => {
    const config: ConnectionConfig = {
      edgeUrl: edgeUrl.trim(),
      token: token.trim(),
      deviceId: deviceId.trim(),
    };
    if (!config.edgeUrl || !config.token || !config.deviceId) {
      setError("All three fields are required.");
      return;
    }
    setBusy(true);
    setError(null);
    setLinkHint(null);

    const client = KometClient.connect({
      edgeUrl: config.edgeUrl,
      token: config.token,
      deviceId: config.deviceId,
    });
    const off = client.onState((state: LinkState) => {
      setLinkHint(state === "host-offline" ? "Host unreachable — is the engine running?" : null);
    });

    try {
      // Wait for the socket, then prove the host answers RPC.
      await waitForOnline(client, PROBE_TIMEOUT_MS);
      await withTimeout(client.engineInfo(), PROBE_TIMEOUT_MS);
      off();
      onConnected(client, config);
    } catch (err) {
      off();
      client.close();
      setError(err instanceof Error ? err.message : String(err));
      setBusy(false);
    }
  };

  return (
    <KeyboardAvoidingView
      style={styles.root}
      behavior={Platform.OS === "ios" ? "padding" : undefined}
    >
      <ScrollView contentContainerStyle={styles.scroll} keyboardShouldPersistTaps="handled">
        <Text style={styles.title}>Komet</Text>
        <Text style={styles.subtitle}>Connect to your engine</Text>

        <Text style={styles.label}>Sync server URL</Text>
        <TextInput
          style={styles.input}
          value={edgeUrl}
          onChangeText={setEdgeUrl}
          placeholder="https://sync.example.com"
          placeholderTextColor="#666"
          autoCapitalize="none"
          autoCorrect={false}
          keyboardType="url"
        />

        <Text style={styles.label}>Sync token</Text>
        <TextInput
          style={styles.input}
          value={token}
          onChangeText={setToken}
          placeholder="KOMET_SYNC_TOKEN"
          placeholderTextColor="#666"
          autoCapitalize="none"
          autoCorrect={false}
          secureTextEntry
        />

        <Text style={styles.label}>Device ID</Text>
        <TextInput
          style={styles.input}
          value={deviceId}
          onChangeText={setDeviceId}
          placeholder="engine device id"
          placeholderTextColor="#666"
          autoCapitalize="none"
          autoCorrect={false}
        />

        {linkHint ? <Text style={styles.hint}>{linkHint}</Text> : null}
        {error ? <Text style={styles.error}>{error}</Text> : null}

        <TouchableOpacity
          style={[styles.button, busy && styles.buttonDisabled]}
          onPress={connect}
          disabled={busy}
        >
          {busy ? (
            <ActivityIndicator color="#fff" />
          ) : (
            <Text style={styles.buttonText}>Connect</Text>
          )}
        </TouchableOpacity>

        <Text style={styles.help}>
          The engine must run with sync enabled (`KOMET_EDGE_URL` + `KOMET_SYNC_TOKEN`), e.g.{" "}
          <Text style={styles.helpMono}>komet headless</Text>. The device id is in{" "}
          <Text style={styles.helpMono}>{"{KOMET_DATA_DIR}/device-id"}</Text>.
        </Text>
      </ScrollView>
    </KeyboardAvoidingView>
  );
}

function waitForOnline(client: KometClient, timeoutMs: number): Promise<void> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      off();
      reject(new Error("Timed out reaching the sync server"));
    }, timeoutMs);
    const off = client.onState((state) => {
      if (state === "online") {
        clearTimeout(timer);
        off();
        resolve();
      } else if (state === "host-offline") {
        clearTimeout(timer);
        off();
        reject(new Error("Engine is offline (host_offline)"));
      }
    });
  });
}

function withTimeout<T>(promise: Promise<T>, timeoutMs: number): Promise<T> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("Engine did not answer")), timeoutMs);
    promise.then(
      (v) => {
        clearTimeout(timer);
        resolve(v);
      },
      (e) => {
        clearTimeout(timer);
        reject(e);
      },
    );
  });
}

const styles = StyleSheet.create({
  root: { flex: 1, backgroundColor: "#0e0f13" },
  scroll: { flexGrow: 1, justifyContent: "center", padding: 24 },
  title: { color: "#fff", fontSize: 34, fontWeight: "700" },
  subtitle: { color: "#9aa0ab", fontSize: 15, marginTop: 4, marginBottom: 28 },
  label: { color: "#c7cad1", fontSize: 13, fontWeight: "600", marginBottom: 6, marginTop: 14 },
  input: {
    backgroundColor: "#1a1c22",
    borderRadius: 10,
    borderWidth: 1,
    borderColor: "#2a2d36",
    color: "#fff",
    fontSize: 15,
    paddingHorizontal: 14,
    paddingVertical: 12,
  },
  button: {
    backgroundColor: "#4f7cff",
    borderRadius: 10,
    alignItems: "center",
    paddingVertical: 14,
    marginTop: 26,
  },
  buttonDisabled: { opacity: 0.5 },
  buttonText: { color: "#fff", fontSize: 16, fontWeight: "600" },
  hint: { color: "#e8b04b", fontSize: 13, marginTop: 14 },
  error: { color: "#ff7a7a", fontSize: 13, marginTop: 14 },
  help: { color: "#6b7080", fontSize: 12, lineHeight: 18, marginTop: 24 },
  helpMono: { color: "#9aa0ab", fontFamily: Platform.OS === "ios" ? "Menlo" : "monospace" },
});
