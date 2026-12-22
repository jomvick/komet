#!/bin/sh

emit() { printf '%s\n' "$1"; }
rid() { printf '%s' "$1" | sed 's/.*"id":\([0-9]*\).*/\1/'; }

read -r line || exit 1
emit "{\"id\":$(rid "$line"),\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{}}}"

read -r line || exit 1
emit "{\"id\":$(rid "$line"),\"result\":{\"sessionId\":\"s-1\"}}"
