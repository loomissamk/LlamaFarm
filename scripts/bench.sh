#!/usr/bin/env bash
# LlamaFarm Model Benchmark
# Tests tool calling, web search, task plan execution, and DB queries via Ollama API.
#
# Usage:
#   ./scripts/bench.sh [OPTIONS]
#
# Options:
#   --host   <url>            LlamaFarm host (default: http://192.168.1.154:42617)
#   --ollama <url>            Ollama API base (default: http://192.168.1.154:11434)
#   --models <m1,m2,...>      Comma-separated model list (default: all from /api/tags)
#   --tests  <t1,t2,...>      Subset: shell,websearch,taskplan,dbquery (default: all)
#   --timeout <secs>          Per-test timeout (default: 90)
#   --out    <file>           Write JSON results to file
#
# Examples:
#   ./scripts/bench.sh
#   ./scripts/bench.sh --host http://localhost:42617 --models qwen3.6:35b,devstral-small-2:latest
#   ./scripts/bench.sh --tests shell,websearch --timeout 60

set -euo pipefail

LLAMAFARM_HOST="${LLAMAFARM_HOST:-http://192.168.1.154:42617}"
OLLAMA_HOST="${OLLAMA_HOST:-http://192.168.1.154:11434}"
MODELS=""
TESTS="shell,websearch,taskplan,dbquery"
TIMEOUT=90
OUT_FILE=""

while [[ $# -gt 0 ]]; do
  case $1 in
    --host)   LLAMAFARM_HOST="$2"; shift 2 ;;
    --ollama) OLLAMA_HOST="$2";    shift 2 ;;
    --models) MODELS="$2";         shift 2 ;;
    --tests)  TESTS="$2";          shift 2 ;;
    --timeout) TIMEOUT="$2";       shift 2 ;;
    --out)    OUT_FILE="$2";       shift 2 ;;
    *) echo "Unknown option: $1" >&2; exit 1 ;;
  esac
done

# Derive Ollama host from LlamaFarm host if not set explicitly
if [[ -z "${OLLAMA_HOST_EXPLICIT:-}" ]]; then
  LF_BASE="${LLAMAFARM_HOST%:*}"
  OLLAMA_HOST="${LF_BASE}:11434"
fi

python3 - \
  "$LLAMAFARM_HOST" "$OLLAMA_HOST" "$MODELS" "$TESTS" "$TIMEOUT" "${OUT_FILE:-}" \
<< 'PYEOF'
import sys, json, time, urllib.request, urllib.error, datetime, textwrap

lf_host, ollama_host, models_arg, tests_arg, timeout_str, out_file = sys.argv[1:]
TIMEOUT = int(timeout_str)

# ── Tool schemas (matches LlamaFarm's actual tool signatures) ─────────────────

TOOLS = {
    "shell": {
        "type": "function",
        "function": {
            "name": "shell",
            "description": "Run a shell command on the system. Returns stdout/stderr.",
            "parameters": {
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "The shell command to run"}
                },
                "required": ["command"],
            },
        },
    },
    "file_write": {
        "type": "function",
        "function": {
            "name": "file_write",
            "description": "Write content to a file.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                },
                "required": ["path", "content"],
            },
        },
    },
    "web_search_tool": {
        "type": "function",
        "function": {
            "name": "web_search_tool",
            "description": "Search the web using DuckDuckGo and return results.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query"},
                    "max_results": {"type": "integer", "default": 5},
                },
                "required": ["query"],
            },
        },
    },
    "web_fetch": {
        "type": "function",
        "function": {
            "name": "web_fetch",
            "description": "Fetch and read the content of a URL.",
            "parameters": {
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                },
                "required": ["url"],
            },
        },
    },
    "task_plan": {
        "type": "function",
        "function": {
            "name": "task_plan",
            "description": (
                "Create or update a structured task plan. "
                "Use hint='create' to start a new plan. "
                "After creating a plan you MUST immediately call the tools needed to execute each step."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "hint": {"type": "string", "enum": ["create", "update", "complete"]},
                    "tasks": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "List of task descriptions to plan",
                    },
                },
                "required": ["hint"],
            },
        },
    },
    "db_query": {
        "type": "function",
        "function": {
            "name": "db_query",
            "description": (
                "Query a database connection. Supports MongoDB and Postgres. "
                "For MongoDB use a JSON query object. For SQL use a SQL string."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "database": {"type": "string", "description": "Connection name (e.g. arxiv, nas-nasa)"},
                    "query": {"description": "Query string (SQL) or JSON object (MongoDB)"},
                    "limit": {"type": "integer", "default": 5},
                },
                "required": ["database", "query"],
            },
        },
    },
}

# ── Test definitions ──────────────────────────────────────────────────────────

SUITE = {
    "shell": {
        "label": "Shell tool",
        "tools": ["shell", "file_write"],
        "prompt": (
            "Use the shell tool to run: echo 'llamafarm_bench_ok' and show me the output. "
            "Call the tool now, do not describe what you will do."
        ),
        "check": lambda r: any(
            tc.get("function", {}).get("name") in ("shell", "file_write")
            for tc in r.get("tool_calls", [])
        ),
        "check_label": "emits shell/file_write call",
    },
    "websearch": {
        "label": "Web search",
        "tools": ["web_search_tool", "web_fetch"],
        "prompt": (
            "Use the web_search_tool to search for 'Streamlit python framework documentation' "
            "and tell me what you find. Call the search tool immediately."
        ),
        "check": lambda r: any(
            tc.get("function", {}).get("name") in ("web_search_tool", "web_fetch")
            for tc in r.get("tool_calls", [])
        ),
        "check_label": "emits web_search_tool/web_fetch call",
    },
    "taskplan": {
        "label": "Task plan + exec",
        "tools": ["task_plan", "shell", "file_write"],
        "prompt": (
            "Use task_plan to create a 2-step plan: "
            "(1) write 'bench_plan_ok' to /tmp/bench_plan.txt using the shell tool, "
            "(2) read it back with shell. "
            "After creating the plan, immediately execute each step using the shell tool. "
            "Do not stop after planning."
        ),
        "check": lambda r: (
            any(tc.get("function", {}).get("name") == "task_plan" for tc in r.get("tool_calls", []))
            or
            any(tc.get("function", {}).get("name") in ("shell", "file_write") for tc in r.get("tool_calls", []))
        ),
        "check_label": "emits task_plan and/or execution tool",
    },
    "dbquery": {
        "label": "DB query",
        "tools": ["db_query"],
        "prompt": (
            "Use the db_query tool to query the 'arxiv' MongoDB database. "
            "Search for papers about 'LLM agents' in the ArXivDB.articles collection, limit 3. "
            "Call the tool immediately."
        ),
        "check": lambda r: any(
            tc.get("function", {}).get("name") == "db_query"
            for tc in r.get("tool_calls", [])
        ),
        "check_label": "emits db_query call",
    },
}

# ── Helpers ───────────────────────────────────────────────────────────────────

def fetch(url, data=None, timeout=30):
    req = urllib.request.Request(
        url,
        data=json.dumps(data).encode() if data else None,
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read())

def get_models(ollama_host):
    try:
        data = fetch(f"{ollama_host}/api/tags", timeout=10)
        return [m["name"] for m in data.get("models", [])]
    except Exception as e:
        print(f"  WARN: could not list models from {ollama_host}: {e}")
        return []

def run_test(ollama_host, model, test_key, test_def, timeout):
    tools = [TOOLS[t] for t in test_def["tools"] if t in TOOLS]
    payload = {
        "model": model,
        "messages": [{"role": "user", "content": test_def["prompt"]}],
        "tools": tools,
        "think": False,
        "stream": False,
        "options": {"num_predict": 2048, "temperature": 0.1},
    }
    t0 = time.time()
    try:
        resp = fetch(f"{ollama_host}/api/chat", payload, timeout=timeout)
    except Exception as e:
        elapsed = time.time() - t0
        return {"status": "ERROR", "elapsed": elapsed, "error": str(e), "tool_calls": []}

    elapsed = time.time() - t0
    msg = resp.get("message", {})
    tool_calls = msg.get("tool_calls", [])
    content = msg.get("content", "")
    passed = test_def["check"](msg)
    return {
        "status": "PASS" if passed else "FAIL",
        "elapsed": elapsed,
        "tool_calls": [tc.get("function", {}).get("name") for tc in tool_calls],
        "content_excerpt": content[:200] if content else "",
        "eval_count": resp.get("eval_count", 0),
    }

# ── Main ──────────────────────────────────────────────────────────────────────

requested_tests = [t.strip() for t in tests_arg.split(",") if t.strip() in SUITE]
if not requested_tests:
    requested_tests = list(SUITE.keys())

print(f"\n{'═'*72}")
print(f"  LlamaFarm Model Benchmark")
print(f"  LlamaFarm : {lf_host}")
print(f"  Ollama    : {ollama_host}")
print(f"  Tests     : {', '.join(requested_tests)}")
print(f"  Time      : {datetime.datetime.now().strftime('%Y-%m-%d %H:%M:%S')}")
print(f"{'═'*72}\n")

# Resolve models
if models_arg.strip():
    all_models = [m.strip() for m in models_arg.split(",") if m.strip()]
else:
    all_models = get_models(ollama_host)
    if not all_models:
        print("No models found. Pass --models explicitly.")
        sys.exit(1)

print(f"  Models to test ({len(all_models)}): {', '.join(all_models)}\n")

results = {}
COL = 14

# Header
hdr = f"{'Model':<28} │"
for tk in requested_tests:
    hdr += f" {SUITE[tk]['label'][:COL]:<{COL}} │"
hdr += f" {'Score':>6}"
print(hdr)
print("─" * len(hdr))

for model in all_models:
    row_results = {}
    row_str = f"  {model:<26} │"
    passed = 0
    for tk in requested_tests:
        td = SUITE[tk]
        r = run_test(ollama_host, model, tk, td, TIMEOUT)
        row_results[tk] = r
        if r["status"] == "PASS":
            passed += 1
            icon = "✓"
            cell = f"{icon} {r['elapsed']:.0f}s"
        elif r["status"] == "ERROR":
            icon = "!"
            cell = f"{icon} ERR"
        else:
            icon = "✗"
            calls = ",".join(r["tool_calls"]) if r["tool_calls"] else "no calls"
            cell = f"{icon} ({calls[:8]})"
        row_str += f" {cell:<{COL}} │"
        sys.stdout.flush()
    row_str += f" {passed}/{len(requested_tests):>3}"
    print(row_str)
    results[model] = row_results

print("─" * len(hdr))
print()

# Detail failures
any_fail = False
for model, model_results in results.items():
    for tk, r in model_results.items():
        if r["status"] != "PASS":
            if not any_fail:
                print("Failures:\n")
                any_fail = True
            print(f"  [{model}] {SUITE[tk]['label']}: {r['status']}")
            if r.get("error"):
                print(f"    error   : {r['error']}")
            if r.get("tool_calls") is not None:
                print(f"    calls   : {r['tool_calls'] or 'none'}")
            if r.get("content_excerpt"):
                print(f"    response: {r['content_excerpt'][:120]!r}")
            print()

if out_file:
    with open(out_file, "w") as f:
        json.dump({
            "host": lf_host,
            "ollama": ollama_host,
            "timestamp": datetime.datetime.utcnow().isoformat(),
            "results": results,
        }, f, indent=2)
    print(f"Results saved to {out_file}")

print(f"{'═'*72}\n")
PYEOF
