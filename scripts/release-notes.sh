#!/usr/bin/env bash
# Prints CHANGELOG.md's section for a version, the GitHub Release's notes
# (R1.28). The section runs from its `## [<version>]` or `## <version>`
# heading to the next `## ` heading, with relative links made absolute at the
# tag. A missing or empty section fails, and so does the release. Read-only.
#
# GitHub refuses a Release body over 125,000 characters. A section longer than
# 120,000 is cut at a `### ` subsection: the text before the first one, every
# `### Upgrading ...` and `### Security`, and the other subsections in order
# until one does not fit, then a line naming what was left out and linking the
# whole section in CHANGELOG.md at the tag. A section whose required parts
# alone do not fit fails.
#
#   scripts/release-notes.sh <version> [changelog]

set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
    echo "usage: $0 <version> [changelog]" >&2
    exit 2
fi
version=${1#v}
changelog=${2:-$(cd "$(dirname "$0")/.." && pwd)/CHANGELOG.md}
[[ -f "$changelog" ]] || { echo "error: no $changelog" >&2; exit 1; }

notes=$(awk -v version="$version" '
    /^## / {
        if (found) exit
        heading = $2
        gsub(/^\[|\]$/, "", heading)
        found = heading == version
        next
    }
    found
' "$changelog" | sed -e '/./,$!d')
# `sed` above drops leading blank lines; `$(...)` drops trailing ones.
if [[ -z "$notes" ]]; then
    echo "error: $changelog has no section for $version (a \`## [$version]\` heading)" >&2
    exit 1
fi
heading=$(awk -v version="$version" '
    /^## / {
        heading = $2
        gsub(/^\[|\]$/, "", heading)
        if (heading == version) { sub(/^## /, ""); print; exit }
    }
' "$changelog")
# The Release page is not the repository: a relative link (`docs/...`, or
# `#anchor` within the changelog) points at the files as tagged.
base="https://github.com/${GITHUB_REPOSITORY:-reef-vcs/reef}/blob/v$version"
printf '%s\n' "$notes" | BASE="$base" perl -pe '
    s{\]\((#[^)]*)\)}{]($ENV{BASE}/CHANGELOG.md$1)}g;
    s{\]\((?![a-z][a-z0-9+.-]*:|#|/)([^)]+)\)}{]($ENV{BASE}/$1)}g;
' | BASE="$base" HEADING="$heading" perl -CS -0777 -ne '
    my $limit = 120_000;
    if (length() <= $limit) { print; exit }
    my @parts = split /^(?=### )/m;
    my $lead = $parts[0] =~ /^### / ? "" : shift @parts;
    my $required = qr/\A### (?:Upgrading\b|Security$)/m;
    # GitHub'\''s heading anchor: lowercase, punctuation dropped, spaces as hyphens.
    (my $anchor = lc $ENV{HEADING}) =~ s/[^\w\- ]//g;
    $anchor =~ tr/ /-/;
    my $footer = sub {
        my $names = @_ > 1 ? join(", ", @_[0 .. $#_ - 1]) . " and $_[-1]" : $_[0];
        "\n\nThese notes are too long for a GitHub Release. The whole section, with $names,"
            . " is in [CHANGELOG.md]($ENV{BASE}/CHANGELOG.md#$anchor).\n";
    };
    my @optional = grep { !/$required/ } @parts;
    my $budget = $limit - length($lead) - length($footer->(map { /\A### (.*)/ } @optional));
    $budget -= length for grep { /$required/ } @parts;
    die "error: the $ENV{HEADING} section is over $limit characters without its optional subsections\n"
        if $budget < 0;
    my ($open, @kept, @left) = (1);
    for my $part (@parts) {
        if ($part =~ /$required/) { push @kept, $part; next }
        if ($open && length $part <= $budget) { $budget -= length $part; push @kept, $part; next }
        $open = 0;
        push @left, $part =~ /\A### (.*)/;
    }
    (my $out = join "", $lead, @kept) =~ s/\s+\z//;
    print $out, $footer->(@left);
'
