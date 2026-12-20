import React, { useState } from "react";
import { StyleSheet, Text, TextInput, TouchableOpacity, View } from "react-native";
import type {
  InputResponse,
  MessagePart,
  PermissionChoice,
  SessionMessageEntry,
  ToolCall,
  UserInputAnswer,
  UserInputQuestion,
} from "../lib/komet/types";

interface Props {
  entry: SessionMessageEntry;
  onPermit: (requestId: string, choice: PermissionChoice) => void;
  onAnswerInput: (requestId: string, answers: UserInputAnswer[]) => void;
}

export default function Transcript({ entry, onPermit, onAnswerInput }: Props) {
  const isUser = entry.role === "user";
  const isSystem = entry.role === "system";

  if (isSystem) {
    return (
      <View style={styles.systemWrap}>
        {entry.parts.map((part) => (
          <SystemPart key={part.id} part={part} />
        ))}
      </View>
    );
  }

  return (
    <View style={[styles.row, isUser ? styles.rowUser : styles.rowAssistant]}>
      <View style={[styles.bubble, isUser ? styles.bubbleUser : styles.bubbleAssistant]}>
        {entry.parts.map((part) => (
          <PartView
            key={part.id}
            part={part}
            isUser={isUser}
            onPermit={onPermit}
            onAnswerInput={onAnswerInput}
          />
        ))}
      </View>
    </View>
  );
}

function PartView({
  part,
  isUser,
  onPermit,
  onAnswerInput,
}: {
  part: MessagePart;
  isUser: boolean;
  onPermit: Props["onPermit"];
  onAnswerInput: Props["onAnswerInput"];
}) {
  switch (part.kind) {
    case "text":
      return <Text style={[styles.text, isUser && styles.textUser]}>{part.text}</Text>;
    case "tool":
      return <ToolChip part={part} />;
    case "permission":
      return part.resolved ? <PermissionResolved part={part} /> : <PermissionCard part={part} onPermit={onPermit} />;
    case "input":
      return part.resolved ? <InputResolved part={part} /> : <InputCard part={part} onAnswerInput={onAnswerInput} />;
    case "error":
      return (
        <View style={styles.errorBox}>
          <Text style={styles.errorText}>⚠ {part.message}</Text>
          {part.detail ? <Text style={styles.errorDetail}>{part.detail}</Text> : null}
        </View>
      );
    case "switch":
      return <Text style={styles.switchText}>⇄ {part.from} → {part.to}</Text>;
    case "compaction":
      return <Text style={styles.switchText}>— context compacted —</Text>;
    default:
      return null;
  }
}

function toolLabel(call: ToolCall): string {
  switch (call.kind) {
    case "exec":
      return `$ ${call.command}`;
    case "readFile":
      return `read ${call.path}`;
    case "writeFile":
      return `write ${call.path}`;
    case "editFile":
      return `edit ${call.path}`;
    case "applyPatch":
      return `patch${call.path ? ` ${call.path}` : ""}`;
    case "search":
      return `search "${call.pattern}"`;
    case "glob":
      return `glob ${call.pattern}`;
    case "webFetch":
      return `fetch ${call.url}`;
    case "webSearch":
      return `search web: ${call.query}`;
    case "todo":
      return "todo list";
    case "mcp":
      return `${call.server}/${call.tool}`;
    case "unknown":
      return call.name;
    default:
      return "tool";
  }
}

function ToolChip({ part }: { part: Extract<MessagePart, { kind: "tool" }> }) {
  const [open, setOpen] = useState(false);
  const label = toolLabel(part.call);
  const status = part.isError ? "✗" : part.resolved === false ? "…" : "✓";
  const color = part.isError ? "#ff8a8a" : part.resolved === false ? "#e8b04b" : "#5b606c";
  return (
    <View style={styles.toolWrap}>
      <TouchableOpacity style={styles.toolChip} onPress={() => setOpen((v) => !v)}>
        <Text style={[styles.toolStatus, { color }]}>{status}</Text>
        <Text style={styles.toolLabel} numberOfLines={open ? undefined : 1}>
          {label}
        </Text>
      </TouchableOpacity>
      {open && part.output ? (
        <Text style={styles.toolOutput} numberOfLines={20}>
          {part.output}
        </Text>
      ) : null}
    </View>
  );
}

function PermissionCard({
  part,
  onPermit,
}: {
  part: Extract<MessagePart, { kind: "permission" }>;
  onPermit: Props["onPermit"];
}) {
  const kindLabel =
    part.permissionKind.kind === "command"
      ? part.permissionKind.cmdline
      : part.permissionKind.kind === "fileWrite"
        ? part.permissionKind.path
        : part.permissionKind.name;
  return (
    <View style={styles.card}>
      <Text style={styles.cardTitle}>Permission requested</Text>
      <Text style={styles.cardBody} numberOfLines={4}>
        {part.summary || kindLabel}
      </Text>
      <View style={styles.cardActions}>
        <TouchableOpacity style={[styles.actionBtn, styles.denyBtn]} onPress={() => onPermit(part.requestId, { type: "deny" })}>
          <Text style={styles.denyText}>Deny</Text>
        </TouchableOpacity>
        <TouchableOpacity style={[styles.actionBtn, styles.allowBtn]} onPress={() => onPermit(part.requestId, { type: "allow" })}>
          <Text style={styles.allowText}>Allow</Text>
        </TouchableOpacity>
        <TouchableOpacity
          style={[styles.actionBtn, styles.allowBtn]}
          onPress={() => onPermit(part.requestId, { type: "allowAlways", scope: "chat" })}
        >
          <Text style={styles.allowText}>Always</Text>
        </TouchableOpacity>
      </View>
    </View>
  );
}

function PermissionResolved({ part }: { part: Extract<MessagePart, { kind: "permission" }> }) {
  const choice = part.decision?.type ?? "resolved";
  return <Text style={styles.resolvedText}>Permission {choice}</Text>;
}

function InputCard({
  part,
  onAnswerInput,
}: {
  part: Extract<MessagePart, { kind: "input" }>;
  onAnswerInput: Props["onAnswerInput"];
}) {
  const [selections, setSelections] = useState<Record<string, string[]>>({});
  const [texts, setTexts] = useState<Record<string, string>>({});

  const submit = () => {
    const answers: UserInputAnswer[] = part.questions.map((q) => ({
      questionId: q.id,
      labels: selections[q.id] ?? [],
      freeText: texts[q.id]?.trim() ? texts[q.id].trim() : null,
    }));
    onAnswerInput(part.requestId, answers);
  };

  return (
    <View style={styles.card}>
      <Text style={styles.cardTitle}>Question</Text>
      {part.questions.map((q: UserInputQuestion) => (
        <QuestionView
          key={q.id}
          question={q}
          selected={selections[q.id] ?? []}
          text={texts[q.id] ?? ""}
          onToggle={(label) =>
            setSelections((prev) => {
              const current = prev[q.id] ?? [];
              const next = q.multiSelect
                ? current.includes(label)
                  ? current.filter((l) => l !== label)
                  : [...current, label]
                : [label];
              return { ...prev, [q.id]: next };
            })
          }
          onText={(t) => setTexts((prev) => ({ ...prev, [q.id]: t }))}
        />
      ))}
      <TouchableOpacity style={[styles.actionBtn, styles.allowBtn, styles.submitBtn]} onPress={submit}>
        <Text style={styles.allowText}>Submit</Text>
      </TouchableOpacity>
    </View>
  );
}

function QuestionView({
  question,
  selected,
  text,
  onToggle,
  onText,
}: {
  question: UserInputQuestion;
  selected: string[];
  text: string;
  onToggle: (label: string) => void;
  onText: (t: string) => void;
}) {
  return (
    <View style={styles.question}>
      {question.header ? <Text style={styles.questionHeader}>{question.header}</Text> : null}
      <Text style={styles.questionText}>{question.question}</Text>
      {question.options.map((opt, i) => {
        const isSel = selected.includes(opt);
        const desc = question.optionDescriptions?.[i];
        return (
          <TouchableOpacity
            key={opt}
            style={[styles.optionBtn, isSel && styles.optionBtnSel]}
            onPress={() => onToggle(opt)}
          >
            <Text style={[styles.optionText, isSel && styles.optionTextSel]}>
              {opt}
              {desc ? `\n${desc}` : ""}
            </Text>
          </TouchableOpacity>
        );
      })}
      {question.allowFreeText ? (
        <TextInput
          style={styles.freeInput}
          value={text}
          onChangeText={onText}
          placeholder="Other…"
          placeholderTextColor="#5b606c"
        />
      ) : null}
    </View>
  );
}

function InputResolved({ part }: { part: Extract<MessagePart, { kind: "input" }> }) {
  const responses = (part.responses ?? []) as InputResponse[];
  const summary = responses
    .map((r) => [...(r.labels ?? []), r.freeText].filter(Boolean).join(", "))
    .filter(Boolean)
    .join(" · ");
  return <Text style={styles.resolvedText}>Answered{summary ? `: ${summary}` : ""}</Text>;
}

function SystemPart({ part }: { part: MessagePart }) {
  if (part.kind === "text") return <Text style={styles.systemText}>{part.text}</Text>;
  if (part.kind === "switch") return <Text style={styles.systemText}>⇄ {part.from} → {part.to}</Text>;
  return null;
}

const styles = StyleSheet.create({
  row: { marginVertical: 4, paddingHorizontal: 12 },
  rowUser: { alignItems: "flex-end" },
  rowAssistant: { alignItems: "flex-start" },
  bubble: { maxWidth: "88%", borderRadius: 14, paddingHorizontal: 12, paddingVertical: 8 },
  bubbleUser: { backgroundColor: "#2b3f66", borderBottomRightRadius: 4 },
  bubbleAssistant: { backgroundColor: "#171a21", borderBottomLeftRadius: 4 },
  text: { color: "#dfe2ea", fontSize: 15, lineHeight: 21 },
  textUser: { color: "#eef2ff" },
  systemWrap: { alignItems: "center", marginVertical: 6 },
  systemText: { color: "#5b606c", fontSize: 12 },
  switchText: { color: "#6b7080", fontSize: 12, fontStyle: "italic", marginVertical: 2 },
  toolWrap: { marginVertical: 2 },
  toolChip: {
    flexDirection: "row",
    alignItems: "center",
    gap: 6,
    backgroundColor: "#101319",
    borderRadius: 8,
    borderWidth: 1,
    borderColor: "#232733",
    paddingHorizontal: 8,
    paddingVertical: 5,
  },
  toolStatus: { fontSize: 11, fontWeight: "700" },
  toolLabel: { color: "#9aa0ab", fontSize: 12, flexShrink: 1 },
  toolOutput: { color: "#7d8394", fontSize: 11, marginTop: 4, fontFamily: "monospace" },
  card: {
    backgroundColor: "#14171f",
    borderRadius: 12,
    borderWidth: 1,
    borderColor: "#e8b04b55",
    padding: 12,
    marginVertical: 6,
    minWidth: 260,
  },
  cardTitle: { color: "#e8b04b", fontSize: 12, fontWeight: "700", textTransform: "uppercase", letterSpacing: 0.5 },
  cardBody: { color: "#dfe2ea", fontSize: 14, marginTop: 6 },
  cardActions: { flexDirection: "row", gap: 8, marginTop: 10 },
  actionBtn: { borderRadius: 8, paddingHorizontal: 14, paddingVertical: 8 },
  allowBtn: { backgroundColor: "#2f6b45" },
  denyBtn: { backgroundColor: "#5c2f35" },
  allowText: { color: "#eafff0", fontWeight: "600", fontSize: 13 },
  denyText: { color: "#ffd9dc", fontWeight: "600", fontSize: 13 },
  submitBtn: { alignSelf: "flex-start", marginTop: 10 },
  resolvedText: { color: "#5b606c", fontSize: 12, fontStyle: "italic", marginVertical: 2 },
  question: { marginTop: 10 },
  questionHeader: { color: "#9aa0ab", fontSize: 12, fontWeight: "600" },
  questionText: { color: "#e8eaf0", fontSize: 14, marginTop: 2, marginBottom: 8 },
  optionBtn: {
    borderRadius: 8,
    borderWidth: 1,
    borderColor: "#2a2d36",
    backgroundColor: "#101319",
    paddingHorizontal: 10,
    paddingVertical: 8,
    marginBottom: 6,
  },
  optionBtnSel: { borderColor: "#4f7cff", backgroundColor: "#1d2a4a" },
  optionText: { color: "#c7cad1", fontSize: 13 },
  optionTextSel: { color: "#fff" },
  freeInput: {
    backgroundColor: "#101319",
    borderRadius: 8,
    borderWidth: 1,
    borderColor: "#2a2d36",
    color: "#fff",
    fontSize: 13,
    paddingHorizontal: 10,
    paddingVertical: 8,
    marginTop: 4,
  },
  errorBox: {
    backgroundColor: "#2a1418",
    borderRadius: 10,
    borderWidth: 1,
    borderColor: "#5c2f35",
    padding: 10,
    marginVertical: 4,
  },
  errorText: { color: "#ff8a8a", fontSize: 13 },
  errorDetail: { color: "#b98a8a", fontSize: 11, marginTop: 4, fontFamily: "monospace" },
});
