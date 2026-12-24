#!/usr/bin/env bash
# Reruns once a Release run's jobs that GitHub cancelled because no hosted macOS arm64 runner was
# acquired, never a real failure or another cancellation. A tag run cancelled by hosted capacity
# needed a person to run `gh run rerun --failed`: 0.5.0 needed 11 reruns (12 attempts). Each
# invocation makes one decision for one completed attempt; the next attempt's workflow_run event
# drives the next pass. MAX_ATTEMPTS (20) bounds the attempts.
#
#   release-retry.sh <run_id> [--check]
#
# GH_REPO must name owner/repo; GH_TOKEN authenticates in CI. TREAT_CANCELLED_AS_CAPACITY=1
# counts any cancelled job as a capacity cancellation. EVENT_ATTEMPT, set from a workflow_run
# event, exits 0 as stale when the run has moved on. With --check, ATTEMPT=N reads that past
# attempt's jobs instead of the latest attempt, and the release.yml run-type refusal is skipped.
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

event_attempt=${EVENT_ATTEMPT:-}
if [[ -n $event_attempt ]]; then
    [[ $event_attempt =~ ^[0-9]+$ ]] || {
        echo "release-retry.sh: EVENT_ATTEMPT must be a number" >&2
        exit 2
    }
fi

capacity_annotation='not acquired by Runner of type hosted'

api() {
    local tries=1
    while ! gh api "$@"; do
        if (( tries >= 3 )); then
            return 1
        fi
        tries=$((tries + 1))
        sleep 10
    done
    return 0
}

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

run=$(api "$run_endpoint")
path=$(jq -r '.path // ""' <<<"$run")
if [[ $check != true && $path != .github/workflows/release.yml ]]; then
    echo "release-retry.sh: run $run_id is $path, not .github/workflows/release.yml" >&2
    exit 2
fi
status=$(jq -r '.status // ""' <<<"$run")
run_attempt=$(jq -r '.run_attempt' <<<"$run")
if [[ -n $event_attempt ]]; then
    if [[ $run_attempt != "$event_attempt" || $status != completed ]]; then
        echo "stale event, attempt $run_attempt is current"
        exit 0
    fi
elif [[ $status != completed ]]; then
    echo "::error::run $run_id is $status, not completed"
    exit 1
fi
conclusion=$(jq -r '.conclusion // ""' <<<"$run")
if [[ $conclusion == success ]]; then
    echo "run $run_id succeeded (attempt $run_attempt)"
    exit 0
fi

jobs=$(api --paginate --slurp "$jobs_endpoint")
needs_human=()
capacity_cancellations=()
all_non_success=()
while IFS=$'\t' read -r name job_conclusion job_id; do
    [[ -n $name ]] || continue
    case "$job_conclusion" in
        success | skipped)
            ;;
        failure | timed_out)
            needs_human+=("$name ($job_conclusion)")
            all_non_success+=("$name ($job_conclusion)")
            ;;
        cancelled)
            all_non_success+=("$name (cancelled)")
            if [[ ${TREAT_CANCELLED_AS_CAPACITY:-} == 1 ]]; then
                capacity_cancellations+=("$name")
            else
                annotations=$(api --paginate --slurp "repos/$GH_REPO/check-runs/$job_id/annotations")
                if jq -e --arg a "$capacity_annotation" \
                    'any(.[][]?; (.message // "") | contains($a))' <<<"$annotations" >/dev/null; then
                    capacity_cancellations+=("$name")
                else
                    reason=$(jq -r '[.[][]? | .message? // empty] | first // "reason other than hosted capacity"' <<<"$annotations")
                    needs_human+=("$name (cancelled: $reason)")
                fi
            fi
            ;;
        *)
            all_non_success+=("$name ($job_conclusion)")
            ;;
    esac
done < <(jq -r '.[].jobs[] | [.name, (.conclusion // ""), (.id | tostring)] | @tsv' <<<"$jobs")

if (( ${#needs_human[@]} > 0 )); then
    echo "::error::run $run_id attempt $run_attempt needs a human: $(join ", " "${needs_human[@]}"); not retried"
    exit 1
fi
if (( ${#capacity_cancellations[@]} == 0 )); then
    if (( ${#all_non_success[@]} > 0 )); then
        detail=$(join ", " "${all_non_success[@]}")
    else
        detail="no failed or cancelled jobs"
    fi
    echo "::error::run $run_id attempt $run_attempt ($conclusion) nothing retryable: $detail; a human is needed"
    exit 1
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
exit 0
