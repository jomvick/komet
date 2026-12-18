#!/usr/bin/env bash
# Sample Komet process memory and CPU during a manually selected workload.
#
# Usage:
#   scripts/mem-smoke.sh --pid <ui-pid> --pid <engine-pid> --seconds 600 --label streaming
#   scripts/mem-smoke.sh --pid <pid> --csv /tmp/komet-memory.csv
#
# Keep the app in its normal state and perform the workload during capture.
# Pass UI, engine, and browser PIDs separately when they should be measured
# together. Linux PSS is preferred so shared pages are not counted twice.
set -euo pipefail

SECONDS_TO_RUN=60
INTERVAL=1
LABEL="capture"
CSV=""
PIDS=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --pid) PIDS+=("$2"); shift 2 ;;
    --seconds) SECONDS_TO_RUN="$2"; shift 2 ;;
    --interval) INTERVAL="$2"; shift 2 ;;
    --label) LABEL="$2"; shift 2 ;;
    --csv) CSV="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,12p' "$0"
      exit 0
      ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

if [[ ${#PIDS[@]} -eq 0 ]]; then
  echo "pass at least one process with --pid" >&2
  exit 2
fi
if ! [[ "$SECONDS_TO_RUN" =~ ^[1-9][0-9]*$ ]] || ! [[ "$INTERVAL" =~ ^[0-9]+([.][0-9]+)?$ ]]; then
  echo "seconds must be a positive integer and interval must be numeric" >&2
  exit 2
fi

python3 - "$SECONDS_TO_RUN" "$INTERVAL" "$LABEL" "$CSV" "${PIDS[@]}" <<'PY'
import csv
import os
import statistics
import sys
import time

duration = int(sys.argv[1])
interval = float(sys.argv[2])
label = sys.argv[3]
csv_path = sys.argv[4]
pids = [int(pid) for pid in sys.argv[5:]]
ticks_per_second = os.sysconf("SC_CLK_TCK")
previous_cpu = None
samples = []
deadline = time.monotonic() + duration

def process_usage(pid):
    base = f"/proc/{pid}"
    with open(f"{base}/stat", encoding="ascii") as stat_file:
        stat = stat_file.read()
    fields = stat.rsplit(")", 1)[1].split()
    cpu_ticks = int(fields[11]) + int(fields[12])
    pss_kb = None
    try:
        with open(f"{base}/smaps_rollup", encoding="ascii") as smaps:
            for line in smaps:
                if line.startswith("Pss:"):
                    pss_kb = int(line.split()[1])
                    break
    except OSError:
        pass
    with open(f"{base}/status", encoding="ascii") as status_file:
        status = status_file.read()
    rss_kb = next(
        int(line.split()[1]) for line in status.splitlines()
        if line.startswith("VmRSS:")
    )
    return pss_kb if pss_kb is not None else rss_kb, rss_kb, cpu_ticks

while True:
    now = time.monotonic()
    usages = []
    for pid in pids:
        try:
            usages.append(process_usage(pid))
        except (FileNotFoundError, ProcessLookupError):
            continue
    if not usages:
        raise SystemExit("none of the selected processes are running")
    pss_kb = sum(item[0] for item in usages)
    rss_kb = sum(item[1] for item in usages)
    cpu_ticks = sum(item[2] for item in usages)
    cpu_pct = None
    if previous_cpu is not None:
        previous_time, previous_ticks = previous_cpu
        elapsed = now - previous_time
        cpu_pct = max(0.0, (cpu_ticks - previous_ticks) / ticks_per_second / elapsed * 100.0)
    previous_cpu = (now, cpu_ticks)
    samples.append((now, pss_kb, rss_kb, cpu_pct))
    if now >= deadline:
        break
    time.sleep(min(interval, max(0.0, deadline - now)))

def percentile(values, fraction):
    values = sorted(values)
    if len(values) == 1:
        return values[0]
    at = (len(values) - 1) * fraction
    low = int(at)
    high = min(low + 1, len(values) - 1)
    return values[low] + (values[high] - values[low]) * (at - low)

pss = [sample[1] for sample in samples]
rss = [sample[2] for sample in samples]
cpu = [sample[3] for sample in samples if sample[3] is not None]
print(f"label={label} samples={len(samples)} pids={','.join(map(str, pids))}")
print(f"PSS MiB: first={pss[0]/1024:.1f} last={pss[-1]/1024:.1f} "
      f"p95={percentile(pss, .95)/1024:.1f} max={max(pss)/1024:.1f}")
print(f"RSS MiB (summed): first={rss[0]/1024:.1f} last={rss[-1]/1024:.1f} "
      f"p95={percentile(rss, .95)/1024:.1f} max={max(rss)/1024:.1f}")
if cpu:
    print(f"CPU % of one core: mean={statistics.mean(cpu):.1f} p95={percentile(cpu, .95):.1f} max={max(cpu):.1f}")
if csv_path:
    with open(csv_path, "w", newline="", encoding="utf-8") as output:
        writer = csv.writer(output)
        writer.writerow(["elapsed_s", "pss_kib", "summed_rss_kib", "cpu_percent_one_core"])
        started = samples[0][0]
        writer.writerows([round(t - started, 3), p, r, c] for t, p, r, c in samples)
    print(f"CSV: {csv_path}")
PY
