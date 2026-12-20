#!/usr/bin/env bash
# Tests scripts/changelog-fold.sh (#603): fragments fold into existing and
# missing Unreleased sections, two fragments for one section both land, the
# README is skipped, unknown sections and malformed fragments are refused
# without changing anything, and a second run changes nothing.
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
[[ "$remaining" == "README.md" ]] ||
    fail "fold should delete fragments and keep README.md, left: $remaining"

# A second run changes nothing.
cp "$tmp/repo/CHANGELOG.md" "$tmp/before"
"$fold" "$tmp/repo" || fail "second fold failed"
if ! diff -u "$tmp/before" "$tmp/repo/CHANGELOG.md" >&2; then
    fail "second run changed CHANGELOG.md"
fi
remaining=$(cd "$tmp/repo/changelog.d" && ls -A)
[[ "$remaining" == "README.md" ]] || fail "second run changed changelog.d: $remaining"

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

echo "ok: changelog-fold"
