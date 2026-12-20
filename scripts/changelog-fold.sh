#!/usr/bin/env bash
# Folds changelog fragments in changelog.d/ into CHANGELOG.md's
# `## [Unreleased]` section (#603). Each fragment names its section on the
# first line (`section: Fixed`) and holds its bullet lines below; README.md
# is skipped. A missing section heading is added in Keep a Changelog order.
# Unknown sections and malformed fragments are refused before anything is
# written or deleted, and a run with no fragments changes nothing.
#
#   scripts/changelog-fold.sh [ROOT]   # default this checkout; `just changelog`

set -euo pipefail

root=${1:-$(cd "$(dirname "$0")/.." && pwd)}
changelog="$root/CHANGELOG.md"
dir="$root/changelog.d"
sections=(Upgrading Added Changed Security Fixed)

[[ -f "$changelog" ]] || { echo "error: no $changelog" >&2; exit 1; }
[[ -d "$dir" ]] || exit 0

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

for section in "${sections[@]}"; do : >"$tmp/$section"; done

folded=()
shopt -s nullglob
for file in "$dir"/*; do
    [[ -f "$file" ]] || continue
    name=$(basename "$file")
    rel=${file#"$root"/}
    [[ "$name" == "README.md" ]] && continue

    header=""
    IFS= read -r header <"$file" || true
    header=${header%$'\r'}
    if [[ "$header" != section:* ]]; then
        echo "error: $rel is malformed: first line must be 'section: <Section>'" >&2
        exit 1
    fi
    section=${header#section:}
    section=${section#"${section%%[![:space:]]*}"}
    section=${section%"${section##*[![:space:]]}"}
    known=0
    for s in "${sections[@]}"; do
        [[ "$s" == "$section" ]] && known=1
    done
    if [[ -z "$section" || "$known" -eq 0 ]]; then
        echo "error: $rel has unknown section '$section' (expected one of: ${sections[*]})" >&2
        exit 1
    fi

    bullets=0
    line_no=1
    while IFS= read -r line || [[ -n "$line" ]]; do
        line=${line%$'\r'}
        line_no=$((line_no + 1))
        if [[ -z "${line//[[:space:]]/}" ]]; then
            continue
        fi
        if [[ "$line" != "- "* ]]; then
            echo "error: $rel:$line_no is malformed: every line after 'section:' must be a bullet starting with '- '" >&2
            exit 1
        fi
        printf '%s\n' "$line" >>"$tmp/$section"
        bullets=$((bullets + 1))
    done < <(tail -n +2 "$file")
    if [[ "$bullets" -eq 0 ]]; then
        echo "error: $rel is malformed: no bullet lines" >&2
        exit 1
    fi
    folded+=("$file")
done
shopt -u nullglob

if [[ ${#folded[@]} -eq 0 ]]; then
    exit 0
fi

printf '@@ADDITIONS\n' >"$tmp/additions"
for section in "${sections[@]}"; do
    if [[ -s "$tmp/$section" ]]; then
        printf '@@SECTION %s\n' "$section" >>"$tmp/additions"
        cat "$tmp/$section" >>"$tmp/additions"
    fi
done

awk '
    function emit(s) { out[++m] = s; last = s }
    BEGIN {
        S[1] = "Upgrading"; S[2] = "Added"; S[3] = "Changed"
        S[4] = "Security"; S[5] = "Fixed"
        for (k = 1; k <= 5; k++) idx[S[k]] = k
    }
    FNR == NR {
        if ($0 == "@@ADDITIONS") next
        if ($0 ~ /^@@SECTION /) {
            k = idx[substr($0, 11)]
            next
        }
        if (k) { cnt[k]++; add[k, cnt[k]] = $0 }
        next
    }
    {
        n++
        L[n] = $0
    }
    END {
        start = 0
        for (i = 1; i <= n; i++) {
            if (L[i] == "## [Unreleased]") { start = i; break }
        }
        if (!start) {
            # After a release renames Unreleased, put the heading back after
            # the intro and before the first release heading.
            first = n + 1
            for (i = 1; i <= n; i++) {
                if (L[i] ~ /^## /) { first = i; break }
            }
            lead = (first > 1 && L[first - 1] != "") ? 1 : 0
            added = lead + 2
            for (i = n; i >= first; i--) L[i + added] = L[i]
            j = first
            if (lead) { L[j] = ""; j++ }
            L[j] = "## [Unreleased]"
            L[j + 1] = ""
            n += added
            start = first + lead
        }
        end = n + 1
        for (i = start + 1; i <= n; i++) {
            if (L[i] ~ /^## /) { end = i; break }
        }
        for (k = 1; k <= 5; k++) {
            h[k] = 0
            for (i = start + 1; i < end; i++) {
                if (L[i] == "### " S[k]) { h[k] = i; break }
            }
        }
        for (i = start + 1; i < end; i++) {
            for (k = 1; k <= 5; k++) {
                if (L[i] ~ ("^### " S[k] "([[:space:]]|$)") && L[i] != "### " S[k]) {
                    print "error: CHANGELOG.md has an ambiguous heading under Unreleased: " L[i] > "/dev/stderr"
                    exit 1
                }
            }
        }
        for (k = 1; k <= 5; k++) {
            p[k] = 0; needblank[k] = 0
            if (cnt[k] == 0) continue
            if (h[k] > 0) {
                p[k] = h[k] + 1
                if (p[k] < end && L[p[k]] == "") p[k]++
                if (p[k] >= end) { p[k] = end; needblank[k] = 1 }
            } else {
                p[k] = end
                for (j = k + 1; j <= 5; j++) {
                    if (h[j] > 0 && h[j] < p[k]) p[k] = h[j]
                }
            }
        }
        for (i = 1; i <= n + 1; i++) {
            # Missing headings go before the next later heading or the next release.
            for (k = 1; k <= 5; k++) {
                if (cnt[k] > 0 && h[k] == 0 && p[k] == i) {
                    if (m > 0 && last != "") emit("")
                    emit("### " S[k])
                    emit("")
                    for (j = 1; j <= cnt[k]; j++) emit(add[k, j])
                    emit("")
                }
            }
            # Existing headings receive their bullets before the first old line.
            for (k = 1; k <= 5; k++) {
                if (cnt[k] > 0 && h[k] > 0 && p[k] == i) {
                    for (j = 1; j <= cnt[k]; j++) emit(add[k, j])
                    if (needblank[k] && m > 0 && last != "") emit("")
                }
            }
            if (i <= n) emit(L[i])
        }
        while (m > 0 && out[m] == "") m--
        for (i = 1; i <= m; i++) print out[i]
    }
' "$tmp/additions" "$changelog" >"$tmp/CHANGELOG.md" || exit 1

cat "$tmp/CHANGELOG.md" >"$changelog"
rm -f -- "${folded[@]}"
