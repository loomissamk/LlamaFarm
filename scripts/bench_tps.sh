#!/usr/bin/env bash
# bench_tps.sh — benchmark tokens-per-second for all Ollama models in the LlamaFarm container
#
# Usage:
#   ./scripts/bench_tps.sh                    # all models
#   ./scripts/bench_tps.sh gpt-oss:120b       # specific model(s)
#   NUM_TOKENS=256 ./scripts/bench_tps.sh     # control output length
#
# Output columns: model | prefill t/s | gen t/s | tokens generated | total time

set -euo pipefail

CONTAINER="${CONTAINER:-LlamaFarm}"
NUM_TOKENS="${NUM_TOKENS:-128}"
PROMPT="${BENCH_PROMPT:-Write a detailed explanation of how transformers work in machine learning, covering attention mechanisms, positional encoding, and multi-head attention.}"

# Colors
RED='\033[0;31m'; GRN='\033[0;32m'; YLW='\033[0;33m'; CYN='\033[0;36m'; BLD='\033[1m'; RST='\033[0m'

# --- model list ----------------------------------------------------------
if [[ $# -gt 0 ]]; then
    MODELS=("$@")
else
    mapfile -t MODELS < <(docker exec "$CONTAINER" ollama list 2>/dev/null \
        | tail -n +2 \
        | awk '{print $1}' \
        | grep -v '^$')
fi

if [[ ${#MODELS[@]} -eq 0 ]]; then
    echo "No models found in container '$CONTAINER'. Is it running?" >&2
    exit 1
fi

# --- helpers -------------------------------------------------------------
ns_to_tps() {
    local count=$1 ns=$2
    if [[ "$ns" -le 0 || "$count" -le 0 ]]; then echo "n/a"; return; fi
    awk "BEGIN { printf \"%.1f\", $count / ($ns / 1e9) }"
}

tps_color() {
    local tps=$1
    if [[ "$tps" == "n/a" ]]; then echo -e "${RED}${tps}${RST}"; return; fi
    local val
    val=$(awk "BEGIN { printf \"%d\", $tps }")
    if   [[ $val -ge 30 ]]; then echo -e "${GRN}${tps}${RST}"
    elif [[ $val -ge 10 ]]; then echo -e "${YLW}${tps}${RST}"
    else                         echo -e "${RED}${tps}${RST}"
    fi
}

# --- header --------------------------------------------------------------
printf '\n%s%s%s\n' "$BLD" "LlamaFarm Ollama TPS Benchmark" "$RST"
printf 'Container : %s\n' "$CONTAINER"
printf 'Max tokens: %s\n' "$NUM_TOKENS"
printf 'Prompt    : %.80s…\n\n' "$PROMPT"
printf '%-32s  %12s  %12s  %8s  %8s\n' "MODEL" "PREFILL t/s" "GEN t/s" "GEN tok" "TIME(s)"
printf '%s\n' "$(printf '%-32s  %12s  %12s  %8s  %8s' | tr ' ' '-' | head -c 80)-"
printf '%0.s-' {1..80}; echo

# --- benchmark loop ------------------------------------------------------
for model in "${MODELS[@]}"; do
    printf '%-32s  ' "$model"

    # Skip cloud/remote models (no local weights)
    size=$(docker exec "$CONTAINER" ollama list 2>/dev/null \
        | awk -v m="$model" '$1==m {print $3$4}')
    if [[ "$size" == "-" ]]; then
        printf '%s\n' "(remote/cloud — skipping)"
        continue
    fi

    payload=$(printf '{"model":"%s","prompt":"%s","stream":false,"options":{"num_predict":%d}}' \
        "$model" \
        "$(echo "$PROMPT" | sed 's/"/\\"/g')" \
        "$NUM_TOKENS")

    start_ts=$(date +%s%3N)

    response=$(docker exec "$CONTAINER" \
        curl -s --max-time 600 \
        -X POST http://127.0.0.1:11434/api/generate \
        -H 'Content-Type: application/json' \
        -d "$payload" 2>&1) || { printf '%s\n' "ERROR (curl failed)"; continue; }

    end_ts=$(date +%s%3N)
    wall_ms=$(( end_ts - start_ts ))

    # parse fields from JSON response
    pe_count=$(echo "$response" | grep -o '"prompt_eval_count":[0-9]*' | grep -o '[0-9]*$' || echo 0)
    pe_dur=$(echo   "$response" | grep -o '"prompt_eval_duration":[0-9]*' | grep -o '[0-9]*$' || echo 0)
    ev_count=$(echo "$response" | grep -o '"eval_count":[0-9]*' | grep -o '[0-9]*$' || echo 0)
    ev_dur=$(echo   "$response" | grep -o '"eval_duration":[0-9]*' | grep -o '[0-9]*$' || echo 0)

    if echo "$response" | grep -q '"error"'; then
        errmsg=$(echo "$response" | grep -o '"error":"[^"]*"' | cut -d'"' -f4)
        printf 'ERROR: %s\n' "${errmsg:0:50}"
        continue
    fi

    prefill_tps=$(ns_to_tps "${pe_count:-0}" "${pe_dur:-0}")
    gen_tps=$(ns_to_tps "${ev_count:-0}" "${ev_dur:-0}")
    wall_s=$(awk "BEGIN { printf \"%.1f\", $wall_ms / 1000 }")

    printf '%12s  %12s  %8s  %8s\n' \
        "$(tps_color "$prefill_tps")" \
        "$(tps_color "$gen_tps")" \
        "${ev_count:-0}" \
        "${wall_s}s"
done

printf '%0.s-' {1..80}; echo
printf '\n%sPrefill%s = prompt ingestion speed  |  %sGen%s = token generation speed\n' \
    "$BLD" "$RST" "$BLD" "$RST"
printf 'Green ≥ 30 t/s  |  Yellow ≥ 10 t/s  |  Red < 10 t/s\n\n'
