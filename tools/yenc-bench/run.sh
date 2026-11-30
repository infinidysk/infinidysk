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

echo 'The benchmark runs up to nine times, then a probe, and takes 3 to 25 minutes. Please keep the machine quiet.' >&2
echo 'When it ends, copy everything between the two ``` lines and paste it back.' >&2
echo >&2
echo '```'
echo "infinidysk yEnc benchmark, commit ${YENC_BENCH_COMMIT:-unknown}"
echo "CPU:${model:- unknown} | $(uname -m) | ${ids:+family/model/stepping ${ids%/} | }${part:+implementer/part $part | }$(nproc) threads | yEnc tier: $tier"
# What can explain a speed that changes between runs: another thread on the same core,
# huge pages that only some buffers get, and other work on the machine.
host() {
  smt=$(cat /sys/devices/system/cpu/smt/active 2>/dev/null)
  thp=$(sed -n 's/.*\[\(.*\)\].*/\1/p' /sys/kernel/mm/transparent_hugepage/enabled 2>/dev/null)
  echo "Host: SMT ${smt:-unknown} | huge pages ${thp:-unknown} | load $(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null)"
}
host
status=0
for run in 1 2; do
  echo
  echo "Run $run"
  paired || status=1
done
# One more run for each other decode kernel that this CPU supports, with rapidyenc lowered
# to the same tier. They compare the two codecs tier by tier.
isa() {
  case "$1" in avx2*) echo 403 ;; avx) echo 381 ;; ssse3*) echo 200 ;; sse2) echo 100 ;; esac
}
run=2
for kernel in $(paired --kernels | cut -d' ' -f2-); do
  [ "$kernel" = "$(paired --kernels | cut -d' ' -f1)" ] && continue
  run=$((run + 1))
  echo
  echo "Run $run: both codecs forced to the $kernel tier"
  YENC_DECODE_ONLY=1 YENC_KERNEL=$kernel RAPIDYENC_DECODE_ISA=$(isa "$kernel") paired || true
done
# Some Intel CPUs gave the Rust kernels two speeds, one per process. The probe starts each
# kernel in many new processes and prints the speed levels it saw. The second binary is
# always loaded at the same address, which tells whether the address of the code decides.
if [ "$(uname -m)" = x86_64 ]; then
  echo
  echo "Probe 1: normal binary"
  paired --probe || true
  echo
  echo "Probe 2: binary at a fixed address"
  paired-static --probe || true
fi
echo
host
echo '```'
if [ "$status" = 1 ]; then
  echo >&2
  echo 'A "GATE: FAIL" line is a useful result, not an error on your side. Please paste it too.' >&2
  echo 'A "NOISY" line means that something else used the CPU. Please paste it and, if you can, run again.' >&2
fi
