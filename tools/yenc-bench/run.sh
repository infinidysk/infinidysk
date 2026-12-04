#!/bin/sh
# Entry point of the volunteer yEnc benchmark image. Prints one block to paste back.
# It reads /proc/cpuinfo and runs the benchmark; it opens no network connection.
flags=" $(grep -m1 -E '^(flags|Features)' /proc/cpuinfo) "
tier=sse2
for x in ssse3 avx avx2 avx512_vbmi2; do
  case "$flags" in *" $x "*) tier=$x ;; esac
done
[ "$(uname -m)" = aarch64 ] && tier=neon
model=
for key in 'model name' Model Hardware; do
  [ -n "$model" ] || model=$(grep -m1 "^$key" /proc/cpuinfo | cut -d: -f2)
done
# Family, model and stepping tell CPU generations apart when the name does not.
ids=$(grep -m3 -E '^(cpu family|model|stepping)[[:space:]]*:' /proc/cpuinfo | cut -d: -f2 | tr -d ' ' | tr '\n' '/')
# arm64 Linux gives no model name, only an implementer and a part number per core.
# Boards with two kinds of core list both.
arm_name() {
  case "$1" in
    0x41/0xd03) echo Cortex-A53 ;; 0x41/0xd04) echo Cortex-A35 ;;
    0x41/0xd05) echo Cortex-A55 ;; 0x41/0xd07) echo Cortex-A57 ;;
    0x41/0xd08) echo Cortex-A72 ;; 0x41/0xd09) echo Cortex-A73 ;;
    0x41/0xd0a) echo Cortex-A75 ;; 0x41/0xd0b) echo Cortex-A76 ;;
    0x41/0xd0c) echo Neoverse-N1 ;; 0x41/0xd0d) echo Cortex-A77 ;;
    0x41/0xd40) echo Neoverse-V1 ;; 0x41/0xd41) echo Cortex-A78 ;;
    0x41/0xd44) echo Cortex-X1 ;; 0x41/0xd46) echo Cortex-A510 ;;
    0x41/0xd47) echo Cortex-A710 ;; 0x41/0xd48) echo Cortex-X2 ;;
    0x41/0xd49) echo Neoverse-N2 ;; 0x41/0xd4d) echo Cortex-A715 ;;
    0x41/0xd4f) echo Neoverse-V2 ;; 0x41/0xd80) echo Cortex-A520 ;;
    0x41/0xd81) echo Cortex-A720 ;; 0xc0/*) echo "Ampere $1" ;;
    0x61/*) echo "Apple $1" ;; *) echo "implementer/part $1" ;;
  esac
}
part=
if [ -z "$model" ]; then
  for id in $(awk -F': ' '/^CPU implementer/ {i=$2} /^CPU part/ {print i "/" $2}' /proc/cpuinfo | sort -u); do
    model="$model${model:+ +} $(arm_name "$id")"
    part="$part${part:+,}$id"
  done
fi

# The commit of the product pull request (#1976) whose kernels this image selects by default.
product=d9b035e6
case "${1:-}" in
  perf) echo 'This mode counts CPU events for 5 to 20 minutes. Please keep the machine quiet.' >&2 ;;
  full) echo 'This mode times every kernel variant and takes 6 to 60 minutes. Please keep the machine quiet.' >&2 ;;
  crc) echo 'This mode times the CRC-32 only and takes one to two minutes. Please keep the machine quiet.' >&2 ;;
  *) echo 'The benchmark runs up to four times, then a short probe, and takes 3 to 10 minutes. Please keep the machine quiet.' >&2 ;;
esac
echo 'When it ends, copy everything between the two ``` lines and paste it back.' >&2
echo >&2
echo '```'
echo "infinidysk yEnc benchmark, commit ${YENC_BENCH_COMMIT:-unknown}, mode ${1:-default}, product kernels of $product"
echo "CPU:${model:- unknown} | $(uname -m) | ${ids:+family/model/stepping ${ids%/} | }${part:+implementer/part $part | }$(nproc) threads | yEnc tier: $tier"
# What can explain a speed that changes between runs: another thread on the same core,
# huge pages that only some buffers get, and other work on the machine.
host() {
  smt=$(cat /sys/devices/system/cpu/smt/active 2>/dev/null)
  thp=$(sed -n 's/.*\[\(.*\)\].*/\1/p' /sys/kernel/mm/transparent_hugepage/enabled 2>/dev/null)
  echo "Host: SMT ${smt:-unknown} | huge pages ${thp:-unknown} | load $(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null)"
}
host
# Linux can forbid a process to load from memory while the address of an earlier store is
# still unknown (Speculative Store Bypass Disable). Kernels before 5.16 do that to every
# process with a seccomp filter, which a Docker container has by default; newer kernels only
# to a process that asks. It changes the speed of both codecs, so every result names it.
bypass=$(paired --store-bypass 2>/dev/null | tail -1)
echo "Linux $(uname -r) | store bypass: ${bypass:-unknown}"

# Two different outcomes, never mixed:
#   status=1  a row was below its floor. That is a result, and the volunteer pastes it.
#   broken=1  a run stopped before its end: a wrong decoded byte, a wrong CRC, a crash. That
#             is a defect of the benchmark or of a kernel. The script then exits with 1, so
#             the image build fails and no such image is published.
status=0
broken=0
# Runs its arguments as a command. `paired` exits with 3 for a row below its floor.
timed() {
  "$@" 2>&1
  code=$?
  case "$code" in
    0) ;;
    3) status=1 ;;
    *)
      broken=1
      echo "ERROR: this run stopped before its end (exit code $code). The lines above say why."
      ;;
  esac
}

# Optional mode: docker run --rm --privileged ghcr.io/infinidysk/yenc-bench perf
# It needs the right to read the CPU's performance counters, which a normal container does
# not have. It starts one kernel in many new processes that all do the same work on the same
# CPU, counts CPU events in each, and prints every event for the slow and for the fast
# processes. It only calls two groups of runs "slow" and "fast" when the run speeds have a
# clear gap; the speed of every run is printed, so the reader can check that.
perf_mode() {
  if ! perf stat -e task-clock true >/dev/null 2>&1; then
    echo 'perf may not count in this container. Start it with:'
    echo '  docker run --rm --privileged ghcr.io/infinidysk/yenc-bench perf'
    return
  fi
  wanted='^(machine_clears|ld_blocks|ld_head|topdown_|mem_bound_stalls|mem_scheduler_block|mem_load_uops_retired|mem_uops_retired|baclears|icache|dtlb_|itlb|longest_lat_cache|uops_retired|uops_issued|br_misp_retired\.all_branches|serialization|decode_restarts|cycles_div_busy|bus_lock|misalign_mem_ref|page-faults$|context-switches$)'
  names=${YENC_PERF_EVENTS:-$(perf list --raw-dump 2>/dev/null | tr ' ' '\n' | grep -E "$wanted" | grep -v -E 'latency|_ps$|lbr|pebs' | sort -u)}
  # Keep the events that this CPU and this kernel count.
  events=
  for name in instructions cycles $names; do
    if perf stat -x, -o /tmp/try.csv -e "$name:u" true >/dev/null 2>&1 && grep -q '^[0-9]' /tmp/try.csv; then
      events="$events $name:u"
    fi
  done
  echo "Events: $(echo $events | wc -w) of $(echo instructions cycles $names | wc -w) candidates count here."
  if taskset -c 0 true 2>/dev/null; then
    pin='taskset -c 0'
    echo 'Every run is pinned to CPU 0.'
  else
    pin=
    echo 'NOT PINNED: this container may not choose a CPU. A speed difference can then come from the CPU.'
  fi
  kernels=$(paired --kernels) || broken=1
  for kernel in $(echo "$kernels" | tr ' ' '\n' | grep -E '^(ssse3-popcnt|avx2-nojmp)$'); do
    : > /tmp/counts.txt
    run=0
    failed=0
    set -- $events
    while [ $# -gt 0 ]; do
      # Four events at a time: the smallest of these CPUs has four counters.
      group="$1${2:+,$2}${3:+,$3}${4:+,$4}"
      n=$#
      [ "$n" -gt 4 ] && n=4
      shift "$n"
      for round in 1 2 3 4 5 6; do
        run=$((run + 1))
        if speed=$(YENC_KERNEL=$kernel perf stat -x, -o /tmp/run.csv -e "$group" -- $pin paired --probe-level 2>/tmp/run.err) && [ -n "$speed" ]; then
          awk -F, -v run="$run" -v speed="$speed" '$1 ~ /^[0-9]/ { print run, speed, $3, $1 }' /tmp/run.csv >> /tmp/counts.txt
        else
          failed=$((failed + 1))
          echo "ERROR: a counted run of $kernel failed with events $group: $(tail -3 /tmp/run.err | tr '\n' ' ')"
        fi
      done
    done
    [ "$failed" = 0 ] || broken=1
    echo
    echo "Events of the $kernel kernel"
    awk '
      { if (!($1 in of_run)) { of_run[$1] = $2; sorted[++runs] = $2 }
        n++; run[n] = $1; event[n] = $3; count[n] = $4 }
      END {
        if (runs == 0) { print "No run counted."; exit }
        for (i = 2; i <= runs; i++) {
          value = sorted[i]
          for (j = i - 1; j >= 1 && sorted[j] > value; j--) sorted[j + 1] = sorted[j]
          sorted[j + 1] = value
        }
        printf "Speed of every run, MB/s, sorted:"
        for (i = 1; i <= runs; i++) printf " %d", sorted[i]
        print ""
        # The widest gap between two neighbours splits the runs. It counts as two levels
        # only when it is above 7%, wider than the spread on each of its sides, and each
        # side has at least 3 runs.
        gap = 0; at = 0
        for (i = 2; i <= runs; i++) if (sorted[i] / sorted[i - 1] - 1 > gap) { gap = sorted[i] / sorted[i - 1] - 1; at = i }
        two = gap > 0.07 && at - 1 >= 3 && runs - at + 1 >= 3
        if (two && (gap <= sorted[at - 1] / sorted[1] - 1 || gap <= sorted[runs] / sorted[at] - 1)) two = 0
        if (two) {
          cut = (sorted[at - 1] + sorted[at]) / 2
          printf "Two levels: %d to %d MB/s in %d runs, and %d to %d MB/s in %d runs. The gap between them is %.0f%%.\n", sorted[1], sorted[at - 1], at - 1, sorted[at], sorted[runs], runs - at + 1, 100 * gap
        } else {
          print "No two levels: no gap above 7% that is wider than the spread on each side and has at least 3 runs on each side. Every run is in the fast column, and the slow column is empty."
        }
        for (i = 1; i <= n; i++) {
          level = (two && of_run[run[i]] < cut) ? "slow" : "fast"
          sum[event[i], level] += count[i]; counted[event[i], level]++; seen[event[i]] = 1
        }
        print ""
        print "| Event | slow, thousands per run | fast, thousands per run | slow / fast | runs slow, fast |"
        print "|---|---:|---:|---:|---|"
        fflush()
        for (name in seen) {
          slow = counted[name, "slow"] ? sprintf("%.0f", sum[name, "slow"] / counted[name, "slow"] / 1000) : "-"
          fast = counted[name, "fast"] ? sprintf("%.0f", sum[name, "fast"] / counted[name, "fast"] / 1000) : "-"
          ratio = (counted[name, "slow"] && sum[name, "fast"] > 0) ? sprintf("%.2f", (sum[name, "slow"] / counted[name, "slow"]) / (sum[name, "fast"] / counted[name, "fast"])) : "-"
          printf "| %s | %s | %s | %s | %d, %d |\n", name, slow, fast, ratio, counted[name, "slow"], counted[name, "fast"] | "sort"
        }
        close("sort")
      }' /tmp/counts.txt
  done
}
if [ "${1:-}" = perf ]; then
  echo
  perf_mode
  echo
  host
  echo '```'
  exit "$broken"
fi
# Optional mode: docker run --rm ghcr.io/infinidysk/yenc-bench crc
# The rows with a CRC, for the CRC of the product and for each candidate to replace it.
if [ "${1:-}" = crc ]; then
  echo
  timed paired --crc
  echo
  host
  echo '```'
  exit "$broken"
fi
kernels=$(paired --kernels) || kernels=
if [ -z "$kernels" ]; then
  broken=1
  echo 'ERROR: the benchmark did not list its kernels.'
fi
# The default run times the kernel that the product selects on this CPU, as the pull request
# ships it, and the candidates to replace it: the same kernel with a dense loop that looks
# at the next block before it stores the current one (`-ahead`, `-reload`), and with each
# loop in a function of its own (`-split`). When the store bypass mitigation is off and the
# kernel lets this container turn it on, every kernel runs again with it on.
#
# The SSSE3 kernel with `popcnt` has its look-ahead variant as a candidate too. On the
# Skymont cores of our own host that kernel has two speed levels, one per process, as on a
# Celeron J6412, and the variant has only the fast one. A Celeron J4125 gained nothing
# from it.
#
# The other tiers have no candidate. The look-ahead loop was slower in the AVX and NEON
# kernels on the hosts that we measured, so those kernels run as the product has them.
chosen=${kernels%% *}
case "$chosen" in
  avx2) names='avx2-ahead-split' ;;
  vbmi2) names='vbmi2-ahead-split' ;;
  ssse3-popcnt) names='ssse3-popcnt-ahead' ;;
  avx | ssse3 | sse2 | neon | '') names= ;;
  *)
    # The first kernel in the list must be one that the product has. A benchmark variant
    # in that place would be timed under the label "product kernel".
    broken=1
    names=
    echo "ERROR: the benchmark selects $chosen, which is not a product kernel."
    ;;
esac
candidates=
for kernel in $names; do
  case " $kernels " in *" $kernel "*) candidates="$candidates $kernel" ;; esac
done
states=given
case "$bypass" in
  *mitigated*) ;;
  *) YENC_SSBD=1 paired --store-bypass 2>/dev/null | tail -1 | grep -q mitigated && states='given on' ;;
esac
run=0
for state in $states; do
  if [ "$state" = on ]; then
    note=', store bypass mitigation on'
    export YENC_SSBD=1
  else
    note=
  fi
  run=$((run + 1))
  echo
  echo "Run $run: product kernel$note"
  if [ "$run" = 1 ]; then
    timed paired
  else
    timed env YENC_DECODE_ONLY=1 paired
  fi
  for kernel in $candidates; do
    run=$((run + 1))
    echo
    echo "Run $run: candidate kernel $kernel$note"
    timed env YENC_DECODE_ONLY=1 YENC_KERNEL="$kernel" paired
  done
done
unset YENC_SSBD
isa() {
  case "$1" in vbmi2*) ;; avx2*) echo 403 ;; avx*) echo 381 ;; ssse3*) echo 200 ;; sse2) echo 100 ;; esac
}
# `full` adds one run for each other kernel that this CPU supports, with rapidyenc lowered
# to the same tier, and probes every kernel. The names with a suffix (`avx-chain`,
# `avx-pre`, `avx2-nojmp`, `avx2-aligned`, `ssse3-popcnt-lane`, `-ahead`, `-reload`, `-sparse`,
# `-split`) are variants that the product does not ship.
if [ "${1:-}" = full ]; then
  for kernel in $(echo "$kernels" | cut -d' ' -f2-); do
    [ "$kernel" = "$chosen" ] && continue
    case " $candidates " in *" $kernel "*) continue ;; esac
    run=$((run + 1))
    echo
    echo "Run $run: both codecs forced to the $kernel tier"
    timed env YENC_DECODE_ONLY=1 YENC_KERNEL="$kernel" RAPIDYENC_DECODE_ISA="$(isa "$kernel")" paired
  done
fi
# Some CPUs gave a kernel two speeds, one per process. The probe starts the kernel in many
# new processes and prints the speed levels it saw.
if [ "$(uname -m)" = x86_64 ]; then
  echo
  echo "Probe"
  if [ "${1:-}" = full ]; then
    timed paired --probe
  else
    timed paired --probe product $candidates
  fi
fi
echo
host
echo '```'
if [ "$broken" = 1 ]; then
  echo >&2
  echo 'The benchmark itself failed (see the ERROR line). That is our defect, not yours. Please paste the output anyway.' >&2
  exit 1
fi
if [ "$status" = 1 ]; then
  echo >&2
  echo 'A "GATE: FAIL" line is a useful result, not an error on your side. Please paste it too.' >&2
  echo 'A "NOISY" line means that something else used the CPU. Please paste it and, if you can, run again.' >&2
fi
