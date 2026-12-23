#!/usr/bin/env bash
# Tests scripts/release-notes.sh: a short section prints unchanged, with its
# relative links made absolute; a section over 120,000 bytes but not
# characters is not cut; a longer one keeps the text before its first
# subsection, its Upgrading and Security subsections, and the others in order
# until one does not fit, whole, then a line linking the full section; and a
# section too long without its optional subsections fails.
#
#   scripts/test-release-notes.sh

set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
notes="$root/scripts/release-notes.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export GITHUB_REPOSITORY=reef-vcs/reef

fail() { echo "test-release-notes: $*" >&2; exit 1; }
chars() { perl -CI -0777 -ne 'print length' <"$1"; }

# `bullets <subsection> <count> <text>`: a subsection of numbered bullets.
bullets() {
    perl -CO -e 'my ($name, $n, $text) = @ARGV; utf8::decode($text);
        print "### $name\n\n", map("- $name $_: $text\n", 1 .. $n), "\n"' "$@"
}

cat >"$tmp/short.md" <<'EOF'
# Changelog

## [1.0.0] - 2027-01-01

Lead text, see [the guide](docs/guide.md).

### Added

- A thing ([ADR 1](docs/adr/1.md), [below](#100---2027-01-01)) ÷ 2.

## [0.9.0] - 2026-12-01

- Old.
EOF
cat >"$tmp/short.expected" <<'EOF'
Lead text, see [the guide](https://github.com/reef-vcs/reef/blob/v1.0.0/docs/guide.md).

### Added

- A thing ([ADR 1](https://github.com/reef-vcs/reef/blob/v1.0.0/docs/adr/1.md), [below](https://github.com/reef-vcs/reef/blob/v1.0.0/CHANGELOG.md#100---2027-01-01)) ÷ 2.
EOF
"$notes" 1.0.0 "$tmp/short.md" >"$tmp/short.out" || fail "short section failed"
cmp -s "$tmp/short.expected" "$tmp/short.out" || {
    diff -u "$tmp/short.expected" "$tmp/short.out" >&2 || true
    fail "a short section changed"
}

# Two-byte characters: over 120,000 bytes, under 120,000 characters.
{
    printf '## [1.0.0]\n\n'
    bullets Added 1000 "$(perl -e 'print "\xc3\xa9" x 85')"
} >"$tmp/wide.md"
sed -e '1,2d' -e '$d' "$tmp/wide.md" >"$tmp/wide.expected"
(( $(wc -c <"$tmp/wide.expected") > 120000 && $(chars "$tmp/wide.expected") <= 120000 )) ||
    fail "the wide section is not over the limit in bytes only"
"$notes" 1.0.0 "$tmp/wide.md" >"$tmp/wide.out" || fail "wide section failed"
cmp -s "$tmp/wide.expected" "$tmp/wide.out" || fail "a section under the limit in characters was cut"

# Upgrading 1,000, Added 70,000, Changed 60,000 (does not fit), Security
# 1,000, Fixed 1,000 (would fit, but comes after the cut): about 133,000.
filler=$(printf 'x%.0s' {1..80})
bullets 'Upgrading from 0.9' 10 "$filler" >"$tmp/upgrading"
bullets Added 700 "$filler" >"$tmp/added"
bullets Changed 600 "$filler" >"$tmp/changed"
bullets Security 10 "$filler" >"$tmp/security"
bullets Fixed 10 "$filler" >"$tmp/fixed"
{
    printf '# Changelog\n\n## [1.0.0] - 2027-01-01\n\nThe lead.\n\n'
    cat "$tmp/upgrading" "$tmp/added" "$tmp/changed" "$tmp/security" "$tmp/fixed"
    printf '## [0.9.0]\n\n- Old.\n'
} >"$tmp/long.md"
(( $(chars "$tmp/long.md") > 120000 )) || fail "the long section is not over the limit"
{
    printf 'The lead.\n\n'
    cat "$tmp/upgrading" "$tmp/added" "$tmp/security"
    printf 'These notes are too long for a GitHub Release. The whole section, with Changed and Fixed, is in [CHANGELOG.md](https://github.com/reef-vcs/reef/blob/v1.0.0/CHANGELOG.md#100---2027-01-01).\n'
} >"$tmp/long.expected"
"$notes" 1.0.0 "$tmp/long.md" >"$tmp/long.out" || fail "long section failed"
(( $(chars "$tmp/long.out") <= 120000 )) || fail "the cut notes are over 120,000 characters"
cmp -s "$tmp/long.expected" "$tmp/long.out" || {
    diff -u "$tmp/long.expected" "$tmp/long.out" | head -40 >&2 || true
    fail "a long section was not cut at a subsection"
}

{
    printf '## [1.0.0]\n\n'
    bullets 'Upgrading from 0.9' 1300 "$filler"
    bullets Added 10 "$filler"
} >"$tmp/required.md"
if "$notes" 1.0.0 "$tmp/required.md" >/dev/null 2>"$tmp/required.err"; then
    fail "a section too long without its optional subsections printed notes"
fi
grep -q 'without its optional subsections' "$tmp/required.err" || fail "no error for a section too long to cut"

echo "test-release-notes: ok"
