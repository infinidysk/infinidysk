#!/usr/bin/env bash
# The steps of the Image scan workflow (.github/workflows/image-scan.yml).
#
#   image-scan.sh waivers             check the rules of .trivyignore.yaml
#   image-scan.sh db                  download the vulnerability database and check its age
#   image-scan.sh scan <tag> gate     scan $IMAGE:<tag>; a finding fails the step
#   image-scan.sh scan <tag> report   the same scan; a finding is only a warning
#
# Run it from the repository root. It needs IMAGE, TRIVY (the scanner image, by digest),
# RUNNER_TEMP, GITHUB_STEP_SUMMARY and GITHUB_OUTPUT.
set -euo pipefail

waivers=.trivyignore.yaml
cache="$RUNNER_TEMP/trivy-cache"
out="$RUNNER_TEMP/image-scan"
if [[ ! -f "$waivers" ]]; then
  echo "::error::$waivers is missing"
  exit 1
fi
mkdir -p "$cache" "$out"

# The scanner gets its cache, the report folder and the waivers: no token, no Docker socket,
# no root. The images are public, so it pulls them without a login.
trivy() {
  docker run --rm --user "$(id -u):$(id -g)" -e TRIVY_DISABLE_TELEMETRY=true \
    -v "$cache:/cache" -v "$out:/out" -v "$PWD/$waivers:/waivers.yaml:ro" \
    "$TRIVY" --cache-dir /cache "$@"
}

# The scanner accepts a waiver with no expiry date, and it ignores a key it does not know: a
# misspelled `paths` waives the CVE in the whole image. So the rules of the file are checked here.
check_waivers() {
  local problems
  problems=$(yq -o=json "$waivers" | jq -r '
    def problems:
      (keys - ["id", "paths", "purls", "statement", "expired_at"] | map("unknown key `\(.)`")[]),
      (if (.id | type) != "string" then "no `id`" else empty end),
      (if (.statement | type) != "string" or (.statement | test("\\S") | not)
        then "no `statement` with the reason" else empty end),
      (if (.expired_at | type) != "string" or (.expired_at | test("^[0-9]{4}-[0-9]{2}-[0-9]{2}$") | not)
        then "no `expired_at` date (yyyy-mm-dd)"
       elif (.expired_at + "T00:00:00Z" | fromdateiso8601) > now + 90 * 86400
        then "`expired_at` is more than 90 days away"
       else empty end);
    (keys - ["vulnerabilities"] | map("unknown key `\(.)`")[]),
    ((.vulnerabilities // [])[] | "waiver \(.id // "?"): \(problems)")
  ')
  if [[ -n "$problems" ]]; then
    echo "$problems"
    echo "::error file=$waivers::the waiver file breaks its rules; the log lists each problem"
    exit 1
  fi
}

download_db() {
  local updated age
  trivy image --download-db-only --no-progress
  # A database that stopped updating would pass every scan.
  updated=$(trivy version --format json \
    | jq -r '.VulnerabilityDB.UpdatedAt | sub("\\.[0-9]+Z$"; "Z") | fromdateiso8601')
  age=$(( $(date +%s) - updated ))
  if (( age < 0 || age > 72 * 3600 )); then
    echo "::error::the vulnerability database is $(( age / 3600 )) hours old"
    exit 1
  fi
  echo "the vulnerability database is $(( age / 3600 )) hours old"
}

scan() {
  local tag=$1 mode=$2 digest arch report gate count total=0
  local list="$out/$tag-findings.md"
  : > "$list"
  # One lookup of the tag, so both platforms, the totals and the gate describe the same image.
  digest=$(docker buildx imagetools inspect "$IMAGE:$tag" --format '{{.Manifest.Digest}}')
  if [[ ! "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]; then
    echo "::error::cannot read the digest of $IMAGE:$tag"
    exit 1
  fi
  {
    echo "\`$tag\` is \`$IMAGE@$digest\`"
    echo
    echo "| Platform | Version | Commit | Fixable, high or critical | Fixable | All |"
    echo "|---|---|---|---|---|---|"
  } >> "$GITHUB_STEP_SUMMARY"
  for arch in amd64 arm64; do
    report="$tag-$arch.json" gate="$tag-$arch-gate.json"
    # Everything the scanner knows, for the totals and the artifact.
    trivy image --image-src remote --platform "linux/$arch" --scanners vuln --skip-db-update \
      --skip-version-check --no-progress --format json --output "/out/$report" "$IMAGE@$digest"
    # The scanner reports an image whose packages it cannot read as an image with no CVE.
    if ! jq -e --arg arch "$arch" '
        .Metadata.ImageConfig.architecture == $arch
        and ([.Results[]? | select(.Class == "os-pkgs" and .Type == "ubuntu") | .Packages[]?] | length > 0)
      ' "$out/$report" > /dev/null; then
      echo "::error::the report for $IMAGE:$tag (linux/$arch) is not for that platform or holds no Ubuntu package list"
      exit 1
    fi
    # What counts: the severity is high or critical, no waiver covers it, and a fix exists.
    trivy convert --format json --severity HIGH,CRITICAL --ignorefile /waivers.yaml \
      --output "/out/$gate" "/out/$report"
    count=$(jq '[.Results[]?.Vulnerabilities[]? | select(.Status == "fixed")] | length' "$out/$gate")
    total=$(( total + count ))
    # Text from the image and the database goes through `clean`: no control character can
    # start a new line, so none of it can become a workflow command or break the table.
    jq -r --arg arch "$arch" --arg count "$count" '
      def clean: tostring | gsub("[[:cntrl:]`|]"; " ");
      [.Results[]?.Vulnerabilities[]?] as $all
      | .Metadata.ImageConfig.config.Labels as $labels
      | "| linux/\($arch) | \($labels["org.opencontainers.image.version"] // "unknown" | clean) | \(($labels["org.opencontainers.image.revision"] // "unknown" | clean)[:12]) | \($count) | \([$all[] | select(.Status == "fixed")] | length) | \($all | length) |"
    ' "$out/$report" >> "$GITHUB_STEP_SUMMARY"
    jq -r --arg tag "$tag" --arg arch "$arch" '
      def clean: tostring | gsub("[[:cntrl:]`|]"; " ");
      .Results[]?
      | (if .Class == "lang-pkgs" then " of \(.Target | clean)" else "" end) as $file
      | .Vulnerabilities[]? | select(.Status == "fixed")
      | "- `\($tag)` linux/\($arch): \(.VulnerabilityID | clean) (\(.Severity | clean | ascii_downcase)) in `\(.PkgName | clean)` \(.InstalledVersion | clean)\($file), fixed in \(.FixedVersion | clean)"
    ' "$out/$gate" >> "$list"
  done
  echo >> "$GITHUB_STEP_SUMMARY"
  if (( total == 0 )); then
    return 0
  fi
  cat "$list"
  { cat "$list"; echo; } >> "$GITHUB_STEP_SUMMARY"
  if [[ "$mode" == gate ]]; then
    echo "findings=$total" >> "$GITHUB_OUTPUT"
    echo "::error::$IMAGE:$tag has $total fixable high or critical findings"
    exit 1
  fi
  echo "::warning::$IMAGE:$tag has $total fixable high or critical findings"
}

case "${1:-} ${3:-}" in
  "waivers ") check_waivers ;;
  "db ") download_db ;;
  "scan gate" | "scan report") scan "$2" "$3" ;;
  *)
    echo "usage: image-scan.sh waivers | db | scan <tag> gate|report" >&2
    exit 2
    ;;
esac
