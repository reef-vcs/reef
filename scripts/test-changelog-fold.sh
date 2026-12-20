#!/usr/bin/env bash
# Tests scripts/changelog-fold.sh (#603): fragments fold into existing and
# missing Unreleased sections, two fragments for one section both land, the
# README and dotfiles are skipped, unknown sections, malformed fragments and
# ambiguous headings are refused without changing anything, CRLF lines are
# cleaned, links in fragments resolve from the repository root, and a second
# run changes nothing.
#
#   scripts/test-changelog-fold.sh

set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
fold="$root/scripts/changelog-fold.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fail() { echo "test-changelog-fold: $*" >&2; exit 1; }

fresh() {
    rm -rf "$tmp/repo"
    mkdir -p "$tmp/repo/changelog.d"
    cat >"$tmp/repo/CHANGELOG.md" <<'EOF'
# Changelog

## [Unreleased]

### Added

- Existing added.

### Fixed

- Existing fixed.

## [0.1.0] - 2026-01-01

### Fixed

- Old fixed.
EOF
}

# Folding: an existing section, a missing one, two fragments for the same
# section, and a README with a bogus section line that must be skipped.
fresh
cat >"$tmp/repo/changelog.d/README.md" <<'EOF'
This README explains fragments and must never be folded.
section: NotASection
EOF
: >"$tmp/repo/changelog.d/.gitkeep"
cat >"$tmp/repo/changelog.d/101-existing.md" <<'EOF'
section: Fixed

- Fixed one (#101).
EOF
cat >"$tmp/repo/changelog.d/102-missing.md" <<'EOF'
section: Security

- Security one (#102).
EOF
cat >"$tmp/repo/changelog.d/201-same-a.md" <<'EOF'
section: Added

- Added A (#201).
EOF
cat >"$tmp/repo/changelog.d/202-same-b.md" <<'EOF'
section: Added

- Added B (#202).
EOF
"$fold" "$tmp/repo" || fail "fold failed"
cat >"$tmp/expected" <<'EOF'
# Changelog

## [Unreleased]

### Added

- Added A (#201).
- Added B (#202).
- Existing added.

### Security

- Security one (#102).

### Fixed

- Fixed one (#101).
- Existing fixed.

## [0.1.0] - 2026-01-01

### Fixed

- Old fixed.
EOF
if ! diff -u "$tmp/expected" "$tmp/repo/CHANGELOG.md" >&2; then
    fail "folded CHANGELOG.md does not match"
fi
remaining=$(cd "$tmp/repo/changelog.d" && ls -A)
expected_remaining=$'.gitkeep\nREADME.md'
[[ "$remaining" == "$expected_remaining" ]] ||
    fail "fold should delete fragments and keep README.md and .gitkeep, left: $remaining"

# A second run changes nothing.
cp "$tmp/repo/CHANGELOG.md" "$tmp/before"
"$fold" "$tmp/repo" || fail "second fold failed"
if ! diff -u "$tmp/before" "$tmp/repo/CHANGELOG.md" >&2; then
    fail "second run changed CHANGELOG.md"
fi
remaining=$(cd "$tmp/repo/changelog.d" && ls -A)
[[ "$remaining" == "$expected_remaining" ]] || fail "second run changed changelog.d: $remaining"

# An unknown section is refused before any fragment is folded.
fresh
cat >"$tmp/repo/changelog.d/103-unknown.md" <<'EOF'
section: Nope

- Unknown (#103).
EOF
cat >"$tmp/repo/changelog.d/104-valid.md" <<'EOF'
section: Fixed

- Should not fold (#104).
EOF
cp "$tmp/repo/CHANGELOG.md" "$tmp/before"
if "$fold" "$tmp/repo" >"$tmp/out" 2>"$tmp/err"; then
    fail "unknown section was accepted"
fi
grep -q "unknown section" "$tmp/err" || fail "unknown section message missing: $(cat "$tmp/err")"
grep -q "103-unknown.md" "$tmp/err" || fail "unknown section message should name the file"
if ! diff -u "$tmp/before" "$tmp/repo/CHANGELOG.md" >&2; then
    fail "refused run changed CHANGELOG.md"
fi
[[ -f "$tmp/repo/changelog.d/103-unknown.md" ]] || fail "refused run deleted the bad fragment"
[[ -f "$tmp/repo/changelog.d/104-valid.md" ]] || fail "refused run deleted a valid fragment"

# A malformed fragment is refused the same way.
fresh
cat >"$tmp/repo/changelog.d/105-malformed.md" <<'EOF'
section: Fixed

not a bullet
EOF
cp "$tmp/repo/CHANGELOG.md" "$tmp/before"
if "$fold" "$tmp/repo" >"$tmp/out" 2>"$tmp/err"; then
    fail "malformed fragment was accepted"
fi
grep -q "105-malformed.md" "$tmp/err" || fail "malformed message should name the file: $(cat "$tmp/err")"
if ! diff -u "$tmp/before" "$tmp/repo/CHANGELOG.md" >&2; then
    fail "malformed fragment changed CHANGELOG.md"
fi
[[ -f "$tmp/repo/changelog.d/105-malformed.md" ]] || fail "malformed fragment was deleted"

# A heading that starts with a section name but carries extra words is
# refused instead of getting a duplicate section.
fresh
cat >"$tmp/repo/CHANGELOG.md" <<'EOF'
# Changelog

## [Unreleased]

### Upgrading from 0.4

- Existing upgrading.

## [0.1.0] - 2026-01-01

### Fixed

- Old fixed.
EOF
cat >"$tmp/repo/changelog.d/106-ambiguous.md" <<'EOF'
section: Upgrading

- New upgrading (#106).
EOF
cp "$tmp/repo/CHANGELOG.md" "$tmp/before"
if "$fold" "$tmp/repo" >"$tmp/out" 2>"$tmp/err"; then
    fail "ambiguous heading was accepted"
fi
grep -q "Upgrading from 0.4" "$tmp/err" || fail "ambiguous heading message missing: $(cat "$tmp/err")"
if ! diff -u "$tmp/before" "$tmp/repo/CHANGELOG.md" >&2; then
    fail "ambiguous heading changed CHANGELOG.md"
fi
[[ -f "$tmp/repo/changelog.d/106-ambiguous.md" ]] || fail "ambiguous heading deleted the fragment"

# CRLF fragments must not put carriage returns into CHANGELOG.md.
fresh
printf 'section: Fixed\r\n\r\n- Fixed CRLF (#107).\r\n' >"$tmp/repo/changelog.d/107-crlf.md"
"$fold" "$tmp/repo" || fail "CRLF fragment failed to fold"
grep -q -- '- Fixed CRLF (#107).' "$tmp/repo/CHANGELOG.md" || fail "CRLF fragment entry missing"
if grep -q $'\r' "$tmp/repo/CHANGELOG.md"; then
    fail "CRLF fragment left a carriage return in CHANGELOG.md"
fi
[[ ! -f "$tmp/repo/changelog.d/107-crlf.md" ]] || fail "CRLF fragment was not deleted"

# Without an Unreleased heading (right after a release), the fold adds one
# after the intro and before the first release heading, then folds normally.
fresh
cat >"$tmp/repo/CHANGELOG.md" <<'EOF'
# Changelog

All notable changes to Reef.

## [0.2.0] - 2026-01-02

### Fixed

- Old fixed.
EOF
cat >"$tmp/repo/changelog.d/108-post-release.md" <<'EOF'
section: Fixed

- Next fixed (#108).
EOF
"$fold" "$tmp/repo" || fail "fold after a release failed"
cat >"$tmp/expected" <<'EOF'
# Changelog

All notable changes to Reef.

## [Unreleased]

### Fixed

- Next fixed (#108).

## [0.2.0] - 2026-01-02

### Fixed

- Old fixed.
EOF
if ! diff -u "$tmp/expected" "$tmp/repo/CHANGELOG.md" >&2; then
    fail "post-release fold did not insert Unreleased in the right place"
fi
remaining=$(cd "$tmp/repo/changelog.d" && ls -A)
[[ -z "$remaining" ]] || fail "post-release fold left fragments: $remaining"

# A second post-release run reuses the inserted heading for its entry.
cat >"$tmp/repo/changelog.d/109-reused.md" <<'EOF'
section: Added

- Reused heading (#109).
EOF
"$fold" "$tmp/repo" || fail "second post-release fold failed"
cat >"$tmp/expected" <<'EOF'
# Changelog

All notable changes to Reef.

## [Unreleased]

### Added

- Reused heading (#109).

### Fixed

- Next fixed (#108).

## [0.2.0] - 2026-01-02

### Fixed

- Old fixed.
EOF
if ! diff -u "$tmp/expected" "$tmp/repo/CHANGELOG.md" >&2; then
    fail "second post-release fold did not reuse the Unreleased heading"
fi
remaining=$(cd "$tmp/repo/changelog.d" && ls -A)
[[ -z "$remaining" ]] || fail "second post-release fold left fragments: $remaining"

# A third post-release run changes nothing.
cp "$tmp/repo/CHANGELOG.md" "$tmp/before"
"$fold" "$tmp/repo" || fail "third post-release fold failed"
if ! diff -u "$tmp/before" "$tmp/repo/CHANGELOG.md" >&2; then
    fail "third post-release run changed CHANGELOG.md"
fi

# A fragment's links resolve from the repository root, as they do once folded.
rm -rf "$tmp/links"
mkdir -p "$tmp/links/docs/adr" "$tmp/links/changelog.d"
: >"$tmp/links/docs/adr/0059.md"
cat >"$tmp/links/changelog.d/999-root-link.md" <<'EOF'
section: Added

- ([ADR 0059](docs/adr/0059.md)) (#999).
EOF
(cd "$tmp/links" && "$root/scripts/doc-links.sh") ||
    fail "doc-links rejected a fragment's root-relative link"
cat >"$tmp/links/changelog.d/999-root-link.md" <<'EOF'
section: Added

- ([ADR 0059](../docs/adr/0059.md)) (#999).
EOF
if (cd "$tmp/links" && "$root/scripts/doc-links.sh") >"$tmp/out" 2>"$tmp/err"; then
    fail "doc-links accepted a fragment's parent-relative link"
fi
grep -q "999-root-link.md" "$tmp/out" || fail "parent-relative link error missing: $(cat "$tmp/out")"

echo "ok: changelog-fold"
