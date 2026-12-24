#!/usr/bin/env bash
# Reruns a Release run's jobs that GitHub cancelled because no hosted macOS arm64 runner was
# acquired, never a real failure. A tag run cancelled by hosted capacity needed a person to run
# `gh run rerun --failed` once the run had ended; this does that automatically, up to
# MAX_ATTEMPTS (20) or the workflow job's six-hour timeout.
#
#   release-retry.sh <run_id> [--check]
#
# GH_REPO must name owner/repo; GH_TOKEN authenticates in CI. TREAT_CANCELLED_AS_CAPACITY=1
# counts any cancelled job as a capacity cancellation. With --check, ATTEMPT=N reads that past
# attempt's jobs instead of the latest attempt.
set -euo pipefail

usage() {
    echo "usage: $0 <run_id> [--check]" >&2
    exit 2
}

[[ $# -ge 1 && $# -le 2 ]] || usage
run_id=$1
[[ $run_id =~ ^[0-9]+$ ]] || usage
check=false
if [[ $# -eq 2 ]]; then
    [[ $2 == --check ]] || usage
    check=true
fi

if [[ -z ${GH_REPO:-} ]]; then
    echo "release-retry.sh: GH_REPO is required" >&2
    exit 2
fi

max_attempts=${MAX_ATTEMPTS:-20}
[[ $max_attempts =~ ^[0-9]+$ ]] || {
    echo "release-retry.sh: MAX_ATTEMPTS must be a number" >&2
    exit 2
}

attempt_override=${ATTEMPT:-}
if [[ -n $attempt_override ]]; then
    if [[ $check != true ]]; then
        echo "release-retry.sh: ATTEMPT is only for --check" >&2
        exit 2
    fi
    [[ $attempt_override =~ ^[0-9]+$ ]] || usage
fi

capacity_annotation='not acquired by Runner of type hosted'

run_endpoint="repos/$GH_REPO/actions/runs/$run_id"
jobs_endpoint="repos/$GH_REPO/actions/runs/$run_id/jobs?filter=latest&per_page=100"
if [[ -n $attempt_override ]]; then
    run_endpoint+="/attempts/$attempt_override"
    jobs_endpoint="repos/$GH_REPO/actions/runs/$run_id/attempts/$attempt_override/jobs?per_page=100"
fi

join() {
    local sep=$1
    shift
    local out=$1
    shift
    local item
    for item in "$@"; do
        out+="$sep$item"
    done
    printf '%s' "$out"
}

while :; do
    run=$(gh api "$run_endpoint")
    status=$(jq -r '.status' <<<"$run")
    while [[ $status != completed ]]; do
        sleep 60
        run=$(gh api "$run_endpoint")
        status=$(jq -r '.status' <<<"$run")
    done
    conclusion=$(jq -r '.conclusion' <<<"$run")
    run_attempt=$(jq -r '.run_attempt' <<<"$run")

    if [[ $conclusion == success ]]; then
        echo "run $run_id succeeded (attempt $run_attempt)"
        exit 0
    fi

    jobs=$(gh api --paginate --slurp "$jobs_endpoint")
    real_failures=()
    capacity_cancellations=()
    while IFS=$'\t' read -r name job_conclusion job_id; do
        case "$job_conclusion" in
            failure | timed_out)
                real_failures+=("$name")
                ;;
            cancelled)
                if [[ ${TREAT_CANCELLED_AS_CAPACITY:-} == 1 ]]; then
                    capacity_cancellations+=("$name")
                else
                    annotations=$(gh api --paginate --slurp \
                        "repos/$GH_REPO/check-runs/$job_id/annotations" 2>/dev/null || printf '[]')
                    if jq -r '.[][]? | .message? // empty' <<<"$annotations" 2>/dev/null |
                        grep -qF "$capacity_annotation"; then
                        capacity_cancellations+=("$name")
                    fi
                fi
                ;;
        esac
    done < <(jq -r '.[].jobs[] | [.name, (.conclusion // ""), (.id | tostring)] | @tsv' <<<"$jobs")

    if (( ${#real_failures[@]} > 0 )); then
        echo "::error::run $run_id failed: $(join ", " "${real_failures[@]}"); real failures are not retried"
        exit 1
    fi
    if (( ${#capacity_cancellations[@]} == 0 )); then
        echo "run $run_id attempt $run_attempt: nothing retryable"
        exit 0
    fi
    if (( run_attempt >= max_attempts )); then
        echo "::error::run $run_id is at attempt $run_attempt (MAX_ATTEMPTS=$max_attempts); not rerunning"
        exit 1
    fi

    names=$(join ", " "${capacity_cancellations[@]}")
    if [[ $check == true ]]; then
        echo "would rerun: $names (attempt $run_attempt)"
        exit 0
    fi

    gh run rerun "$run_id" --failed
    echo "::notice::rerunning $names (attempt $run_attempt)"
    sleep 30
done
