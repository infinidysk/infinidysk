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
part=$(grep -m1 '^CPU part' /proc/cpuinfo | cut -d: -f2 | tr -d ' ')

echo 'The benchmark runs twice and takes 2 to 10 minutes. Please keep the machine quiet.' >&2
echo 'When it ends, copy everything between the two ``` lines and paste it back.' >&2
echo >&2
echo '```'
echo "infinidysk yEnc benchmark, commit ${YENC_BENCH_COMMIT:-unknown}"
echo "CPU:${model:- unknown} | $(uname -m) | ${ids:+family/model/stepping ${ids%/} | }${part:+part $part | }$(nproc) threads | yEnc tier: $tier"
status=0
for run in 1 2; do
  echo
  echo "Run $run"
  paired || status=1
done
echo '```'
if [ "$status" = 1 ]; then
  echo >&2
  echo 'A "GATE: FAIL" line is a useful result, not an error on your side. Please paste it too.' >&2
fi
