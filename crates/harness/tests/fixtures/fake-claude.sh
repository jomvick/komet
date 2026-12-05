#!/bin/sh
# Fake Claude Code CLI for komet-harness tests.
#
# Reads the first stream-json user line from stdin, picks a scenario from the
# prompt text, and plays a scripted stream-json transcript on stdout —
# including control-channel round-trips read back from stdin. Frame shapes
# mirror live captures from CLI 2.1.228. Driven by
# crates/harness/tests/claude.rs.

model=""
effort=""
while [ $# -gt 0 ]; do
    case "$1" in
        --model)
            model="$2"
            shift 2
            ;;
        --effort)
            effort="$2"
            shift 2
            ;;
        *)
            shift
            ;;
    esac
done

# Haiku has no --effort ladder (thinking is a toggle). Mirror live CLI
# rejection so leftover Medium/High from another model cannot slip through.
case "$model" in
    *haiku*)
        if [ -n "$effort" ]; then
            echo "error: --effort is not supported for model $model" >&2
            exit 2
        fi
        ;;
esac

read -r first || exit 1

emit() { printf '%s\n' "$1"; }

case "$first" in

*scenario:happy*)
  emit '{"type":"system","subtype":"init","model":"claude-fable-5","tools":["Bash","Read"],"cwd":"/tmp","session_id":"sess-1"}'
  # Re-emitted init mid-run (background-task wakeup): must be deduped.
  emit '{"type":"system","subtype":"init","model":"claude-fable-5","tools":["Bash","Read"],"cwd":"/tmp","session_id":"sess-1"}'
  # Post-init system subtypes the 2.1.x CLI emits (thinking accounting,
  # session state): must be tolerated and dropped.
  emit '{"type":"system","subtype":"thinking_tokens","tokens":12}'
  emit '{"type":"system","subtype":"session_state_changed","state":"running"}'
  emit '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"pondering"}}}'
  emit '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello"}}}'
  # Subagent frames (parent_tool_use_id set): tagged, never in the parent feed.
  emit '{"type":"stream_event","parent_tool_use_id":"sub-1","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"SUBAGENT"}}}'
  emit '{"type":"assistant","parent_tool_use_id":"sub-1","message":{"content":[{"type":"tool_use","id":"sub-tool","name":"Bash","input":{"command":"echo sub"}}]}}'
  emit '{"type":"user","parent_tool_use_id":"sub-1","message":{"content":[{"type":"tool_result","tool_use_id":"sub-tool","is_error":false}]}}'
  emit '{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"text","text":"Hello"},{"type":"tool_use","id":"tool-1","name":"Bash","input":{"command":"ls -la"}},{"type":"tool_use","id":"tool-2","name":"mcp__linear__search","input":{"q":"bug"}}]}}'
  emit '{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"tool-1","is_error":false},{"type":"tool_result","tool_use_id":"tool-2","is_error":true}]}}'
  # Informational rate-limit status: stays quiet.
  emit '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}'
  emit '{"type":"result","subtype":"success","result":"done!","errors":[],"usage":{"input_tokens":10,"output_tokens":20},"session_id":"sess-1","total_cost_usd":0.01}'
  ;;

*scenario:wake*)
  # Eager-done + wake, the live-verified 2.1.228 background-subagent shape:
  # the parent turn settles with result #1 while the subagent still runs;
  # tagged subagent traffic continues; the CLI then wakes with a second init
  # (SAME session id) and settles the wake turn with result #2.
  emit '{"type":"system","subtype":"init","model":"claude-fable-5","tools":["Bash"],"cwd":"/tmp","session_id":"sess-wake"}'
  emit '{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"toolu_agent","name":"Agent","input":{"description":"background task","run_in_background":true}}]}}'
  emit '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"LAUNCHED"}}}'
  emit '{"type":"result","subtype":"success","result":"LAUNCHED","errors":[],"usage":{"input_tokens":5,"output_tokens":5},"session_id":"sess-wake"}'
  # Background subagent interior, after the eager done.
  emit '{"type":"stream_event","parent_tool_use_id":"toolu_agent","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"sub working"}}}'
  emit '{"type":"assistant","parent_tool_use_id":"toolu_agent","message":{"content":[{"type":"tool_use","id":"sub-t1","name":"Bash","input":{"command":"sleep 1"}}]}}'
  emit '{"type":"user","parent_tool_use_id":"toolu_agent","message":{"content":[{"type":"tool_result","tool_use_id":"sub-t1","is_error":false}]}}'
  # The wake turn: re-init (deduped), untagged output, second result.
  emit '{"type":"system","subtype":"init","model":"claude-fable-5","tools":["Bash"],"cwd":"/tmp","session_id":"sess-wake"}'
  emit '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"subagent finished"}}}'
  emit '{"type":"result","subtype":"success","result":"wrapped up","errors":[],"usage":{"input_tokens":3,"output_tokens":3},"session_id":"sess-wake"}'
  ;;

*scenario:automation-read-only*)
  emit '{"type":"system","subtype":"init","model":"claude-fable-5","tools":["Read","Bash","Edit"],"cwd":"/tmp","session_id":"sess-automation"}'
  emit '{"type":"control_request","request_id":"auto-read","request":{"subtype":"can_use_tool","tool_name":"Read","input":{"file_path":"README.md"}}}'
  read -r read_resp || exit 1
  case "$read_resp" in *'"request_id":"auto-read"'*'"behavior":"allow"'*) ;; *) exit 2 ;; esac
  emit '{"type":"control_request","request_id":"auto-shell","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"git status --short"}}}'
  read -r shell_resp || exit 1
  case "$shell_resp" in *'"request_id":"auto-shell"'*'"behavior":"allow"'*) ;; *) exit 3 ;; esac
  emit '{"type":"control_request","request_id":"auto-write","request":{"subtype":"can_use_tool","tool_name":"Edit","input":{"file_path":"src/lib.rs","new_string":"bad"}}}'
  read -r write_resp || exit 1
  case "$write_resp" in *'"request_id":"auto-write"'*'"behavior":"deny"'*'Automation is read-only'*) ;; *) exit 4 ;; esac
  emit '{"type":"control_request","request_id":"auto-question","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"header":"Choice","question":"Pick one","options":["A","B"]}]}}}'
  read -r question_resp || exit 1
  case "$question_resp" in *'"behavior":"allow"'*'"Pick one":"B"'*) ;; *) exit 5 ;; esac
  emit '{"type":"result","subtype":"success","result":"read-only automation completed","errors":[],"usage":{"input_tokens":1,"output_tokens":1},"session_id":"sess-automation"}'
  ;;

*scenario:askuser*)
  emit '{"type":"system","subtype":"init","model":"claude-fable-5","tools":["Bash"],"cwd":"/tmp","session_id":"sess-ask"}'
  # A plain tool permission request: must be auto-allowed.
  emit '{"type":"control_request","request_id":"cr-0","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"}}}'
  read -r resp0 || exit 1
  case "$resp0" in
  *'"request_id":"cr-0"'*'"behavior":"allow"'*) ;;
  *)
    emit '{"type":"result","subtype":"error_during_execution","errors":["bash tool was not allowed"],"usage":{"input_tokens":1,"output_tokens":1},"session_id":"sess-ask"}'
    exit 0
    ;;
  esac
  # AskUserQuestion: must be intercepted and answered via updatedInput.answers.
  emit '{"type":"control_request","request_id":"cr-1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"header":"Choice","question":"Pick one","options":["A","B"],"multiSelect":false}]}}}'
  read -r resp1 || exit 1
  case "$resp1" in
  *'"behavior":"allow"'*)
    case "$resp1" in
    *'"Pick one":"B"'*)
      emit '{"type":"result","subtype":"success","result":"answered","errors":[],"usage":{"input_tokens":1,"output_tokens":1},"session_id":"sess-ask"}'
      ;;
    *)
      emit '{"type":"result","subtype":"error_during_execution","errors":["answers missing from updatedInput"],"usage":{"input_tokens":1,"output_tokens":1},"session_id":"sess-ask"}'
      ;;
    esac
    ;;
  *)
    emit '{"type":"result","subtype":"error_during_execution","errors":["AskUserQuestion was denied"],"usage":{"input_tokens":1,"output_tokens":1},"session_id":"sess-ask"}'
    ;;
  esac
  ;;

*scenario:steer*)
  emit '{"type":"system","subtype":"init","model":"claude-fable-5","tools":[],"cwd":"/tmp","session_id":"sess-steer"}'
  emit '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"first"}}}'
  # The queued steering user line, applied at "the step boundary" (here: now).
  read -r steer || exit 1
  content=$(printf '%s\n' "$steer" | sed 's/.*"content":"\([^"]*\)".*/\1/')
  emit "{\"type\":\"stream_event\",\"parent_tool_use_id\":null,\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"steered:$content\"}}}"
  emit '{"type":"result","subtype":"success","result":"steered","errors":[],"usage":{"input_tokens":1,"output_tokens":1},"session_id":"sess-steer"}'
  ;;

*scenario:interrupt*)
  emit '{"type":"system","subtype":"init","model":"claude-fable-5","tools":[],"cwd":"/tmp","session_id":"sess-int"}'
  # Wedge without reading stdin — forces the SIGTERM escalation path.
  exec sleep 30
  ;;

*'"subtype":"initialize"'*|*'"subtype":"get_context_usage"'*|*'"subtype":"list_models"'*|*'"subtype":"supported_models"'*|*'"subtype":"supportedModels"'*)
  # Command discovery, context usage, and model discovery probes.
  line="$first"
  while [ -n "$line" ]; do
    case "$line" in
    *'"subtype":"list_models"'*)
      # CLI 2.1.x model discovery: alias ids + the CLI's own capability
      # fields (mirrors the live `list_models` capture). CLAUDE_LEGACY_MODELS
      # mimics a build that does not know the subtype yet.
      rid=$(printf '%s\n' "$line" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
      if [ "$CLAUDE_FAIL_MODELS" = "1" ] || [ "$CLAUDE_LEGACY_MODELS" = "1" ]; then
        emit "{\"type\":\"control_response\",\"response\":{\"subtype\":\"error\",\"request_id\":\"$rid\",\"error\":\"Unsupported control request subtype: list_models\"}}"
      else
        emit "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$rid\",\"response\":{\"models\":[{\"value\":\"default\",\"resolvedModel\":\"claude-opus-4-8[1m]\",\"displayName\":\"Default (recommended)\",\"description\":\"Use the default model (currently Opus 4.8 (1M context))\",\"supportsEffort\":true,\"supportedEffortLevels\":[\"low\",\"medium\",\"high\",\"xhigh\",\"max\"],\"supportsFastMode\":true},{\"value\":\"opus[1m]\",\"resolvedModel\":\"claude-opus-4-8[1m]\",\"displayName\":\"Opus\",\"description\":\"Opus 4.8 with 1M context\",\"supportsEffort\":true,\"supportedEffortLevels\":[\"low\",\"medium\",\"high\",\"xhigh\",\"max\"],\"supportsFastMode\":true},{\"value\":\"sonnet\",\"resolvedModel\":\"claude-sonnet-5\",\"displayName\":\"Sonnet\",\"description\":\"Sonnet 5\",\"supportsEffort\":true,\"supportedEffortLevels\":[\"low\",\"medium\",\"high\",\"xhigh\",\"max\"]},{\"value\":\"haiku\",\"resolvedModel\":\"claude-haiku-4-5-20251001\",\"displayName\":\"Haiku\",\"description\":\"Haiku 4.5\"}]}}}"
      fi
      ;;
    *'"subtype":"initialize"'*)
      rid=$(printf '%s\n' "$line" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
      emit "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$rid\",\"response\":{\"commands\":[{\"name\":\"review\",\"description\":\"Review a pull request\",\"argumentHint\":\"[pr number]\"},{\"name\":\"compact\",\"description\":\"Compact the conversation\",\"argumentHint\":\"\"},{\"name\":\"\",\"description\":\"nameless: dropped\"}],\"output_style\":\"default\"}}}"
      ;;
    *'"subtype":"get_context_usage"'*)
      rid=$(printf '%s\n' "$line" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
      emit "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$rid\",\"response\":{\"totalTokens\":1234,\"maxTokens\":200000,\"categories\":[{\"name\":\"Skills\",\"tokens\":500,\"color\":\"warning\"}],\"memoryFiles\":[{\"path\":\"/tmp/CLAUDE.md\",\"type\":\"Project\",\"tokens\":100}],\"mcpTools\":[{\"name\":\"search\",\"serverName\":\"codegraph\",\"tokens\":50,\"isLoaded\":true}],\"skills\":{\"skillFrontmatter\":[{\"name\":\"custom-skill\",\"source\":\"userSettings\",\"tokens\":50},{\"name\":\"dataviz\",\"source\":\"built-in\",\"tokens\":382}]}}}}"
      ;;
    *'"subtype":"supported_models"'*|*'"subtype":"supportedModels"'*)
      rid=$(printf '%s\n' "$line" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
      if [ "$CLAUDE_FAIL_MODELS" = "1" ]; then
        emit "{\"type\":\"control_response\",\"response\":{\"subtype\":\"error\",\"request_id\":\"$rid\",\"error\":\"unsupported\"}}"
      else
        emit "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$rid\",\"response\":{\"models\":[{\"id\":\"claude-fable-5\",\"name\":\"Fable 5 (Live)\"},{\"id\":\"claude-opus-5\",\"name\":\"Opus 5 (Live)\"},{\"id\":\"claude-haiku-4-5\",\"name\":\"Haiku 4.5\"}]}}}"
      fi
      ;;
    esac
    read -r -t 1 line || break
  done
  exec sleep 30
  ;;

*scenario:error*)
  emit '{"type":"system","subtype":"init","model":"claude-fable-5","tools":[],"cwd":"/tmp","session_id":"sess-err"}'
  # Terse assistant-level error code with no content.
  emit '{"type":"assistant","parent_tool_use_id":null,"message":{"content":[]},"error":"rate_limit"}'
  # Hard-rejected claude.ai usage window.
  emit '{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"five_hour"}}'
  # Result error with an EMPTY errors array: needs fallback wording.
  emit '{"type":"result","subtype":"error_max_turns","errors":[],"usage":{"input_tokens":1,"output_tokens":2},"session_id":"sess-err"}'
  ;;

*scenario:context-live*)
  emit '{"type":"system","subtype":"init","model":"claude-fable-5","tools":[],"cwd":"/tmp","session_id":"sess-ctx"}'
  emit '{"type":"result","subtype":"success","result":"ok","errors":[],"usage":{"input_tokens":10,"output_tokens":2},"session_id":"sess-ctx"}'
  read -r ctx || exit 1
  case "$ctx" in
  *'"subtype":"get_context_usage"'*)
    rid=$(printf '%s\n' "$ctx" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
    emit "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$rid\",\"response\":{\"totalTokens\":9999,\"maxTokens\":200000}}}"
    ;;
  *)
    emit '{"type":"result","subtype":"error_during_execution","errors":["expected get_context_usage"],"usage":{"input_tokens":0,"output_tokens":0},"session_id":"sess-ctx"}'
    ;;
  esac
  ;;

*)
  emit '{"type":"result","subtype":"error_during_execution","errors":["unknown scenario"],"usage":{"input_tokens":0,"output_tokens":0},"session_id":"sess-x"}'
  ;;
esac
