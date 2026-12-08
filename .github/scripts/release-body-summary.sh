#!/usr/bin/env bash
# Manage the LLM summary block at the top of a GitHub Release body.
#
# Usage:
#   release-body-summary.sh strip                 # stdin -> stdout (removes top summary block)
#   release-body-summary.sh apply <summary-file>  # body on stdin -> updated body on stdout
#
# Exit codes:
#   0  Success (stdout contains stripped notes or updated body)
#   1  Malformed top marker or unsafe summary (warning on stderr; fail open)
#   2  No update needed (empty summary, or body does not start with a release-please heading)

set -euo pipefail

CMD="${1:-}"
case "$CMD" in
  strip)
    if [[ $# -ne 1 ]]; then
      echo "Usage: $0 strip" >&2
      exit 1
    fi
    SUMMARY_FILE=""
    ;;
  apply)
    if [[ $# -ne 2 ]]; then
      echo "Usage: $0 apply <summary-file>" >&2
      exit 1
    fi
    SUMMARY_FILE="$2"
    ;;
  *)
    echo "Usage: $0 strip | apply <summary-file>" >&2
    exit 1
    ;;
esac

exec perl -e '
  use strict;
  use warnings;

  my ($cmd, $summary_file) = @ARGV;
  my $START = "<!-- release-summary:start -->";
  my $END   = "<!-- release-summary:end -->";

  binmode STDIN,  ":raw";
  binmode STDOUT, ":raw";

  my $body = do { local $/; <STDIN> };
  $body = "" unless defined $body;
  $body =~ s/\r\n?/\n/g;

  sub strip_top_block {
    my ($text) = @_;
    if ($text =~ /\A(?:[ \t]*\n)*[ \t]*\Q$START\E[ \t]*(?:\n|\z)/) {
      my $rest = substr($text, $+[0]);
      if ($rest =~ /^[ \t]*\Q$END\E[ \t]*(?:\n|\z)/m) {
        my $after = substr($rest, $+[0]);
        $after =~ s/\A(?:[ \t]*\n)+//;
        return (1, $after);
      }
      print STDERR "::warning::Found $START without matching $END; leaving release body unchanged\n";
      exit 1;
    }
    return (0, $text);
  }

  my (undef, $stripped) = strip_top_block($body);

  if ($cmd eq "strip") {
    print $stripped;
    exit 0;
  }

  open my $fh, "<:raw", $summary_file or do {
    print STDERR "::warning::Cannot read summary file $summary_file: $!\n";
    exit 1;
  };
  my $summary = do { local $/; <$fh> };
  close $fh;
  $summary = "" unless defined $summary;
  $summary =~ s/\r\n?/\n/g;
  $summary =~ s/\A\s+//;
  $summary =~ s/\s+\z//;

  exit 2 unless length $summary;

  if ($summary =~ /<!--|-->/) {
    print STDERR "::warning::Summary contains HTML comment markers; leaving release body unchanged\n";
    exit 1;
  }

  my $changelog = $stripped;
  $changelog =~ s/\A(?:[ \t]*\n)+//;

  if ($changelog !~ /\A#{2,3}[ \t]+(?:\[?[0-9]+\.[0-9]+\.[0-9]+[^\s\]]*\]?\([^)]+\)|[0-9]+\.[0-9]+\.[0-9]+\S*)[ \t]+\([0-9]{4}-[0-9]{2}-[0-9]{2}\)/) {
    print STDERR "::notice::Release body does not start with a release-please version heading; leaving it unchanged\n";
    exit 2;
  }

  print "$START\n\n$summary\n\n---\n\n$END\n\n$changelog";
' "$CMD" "$SUMMARY_FILE"
