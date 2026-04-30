# Local Lab Deployment Runbook

This runbook is for the operator-owned lab environments used to validate LlamaFarm against real Docker hosts, preserved Ollama stores, and mixed GPU/CPU nodes.

## Goals

- redeploy without losing local operator state
- reuse existing Ollama model storage whenever possible
- use NVIDIA only on hosts that actually expose a working GPU stack
- keep one repeatable acceptance smoke that proves task-plan execution works end-to-end

## Deployment Modes

### 1. Bundled runtime on NVIDIA hosts

Use this on the primary GPU boxes where LlamaFarm and Ollama run in the same container.

```bash
./scripts/docker/up-bundle-nvidia.sh
```

What this uses:

- compose file: `docker-compose.bundle.yml`
- persistent volume: `llamafarm-bundle-data`
- data mount inside container: `/llamafarm-data`
- default UI/API port: `42617`

What not to do:

- do not run `docker compose down -v`
- do not delete `llamafarm-bundle-data` unless the goal is a full reset

Why:

- the bundled container keeps Ollama models under `/llamafarm-data/.ollama`
- preserving the named volume avoids re-pulling large models such as `gpt-oss:120b`

### 2. CPU-only runtime with host Ollama

Use this on low-power nodes where LlamaFarm should stay containerized but Ollama is already managed outside the bundle.

```bash
docker compose up -d --build
```

What this uses:

- compose file: `docker-compose.yml`
- persistent volume: `llamafarm-data`
- container name: `LlamaFarm`

Requirements:

- host Ollama must already be reachable at `http://127.0.0.1:11434`
- do not wipe the host Ollama volume/store during LlamaFarm redeploys

## Verification

### Health

```bash
curl -fsS http://127.0.0.1:42617/health
docker ps --filter name=LlamaFarm
```

### Volume reuse

Bundled mode:

```bash
docker inspect LlamaFarm --format '{{json .Mounts}}'
docker volume inspect llamafarm-bundle-data
docker exec LlamaFarm ollama list
```

CPU/host-Ollama mode:

```bash
docker inspect LlamaFarm --format '{{json .Mounts}}'
docker volume inspect llamafarm-data
```

### NVIDIA confirmation

Run only on GPU hosts:

```bash
docker exec LlamaFarm nvidia-smi -L
docker inspect LlamaFarm --format '{{json .HostConfig.DeviceRequests}}'
```

Expected outcome:

- the container sees the intended NVIDIA GPU
- Docker device requests are present

## Acceptance Smoke

Use this prompt against `/agent` after each GPU-host redeploy. The runtime must create a task plan first, then actually execute the plan instead of stopping at the plan summary or asking for a `plan_id`.

Prompt:

```text
Use task_plan first because this request is multi-step. Then complete the plan end-to-end using real tools: create a directory named rust_kernel in the workspace, run pwd and ls -d rust_kernel to verify it exists, delete the directory, and answer with the verification output plus whether cleanup succeeded. Do not stop after planning.
```

One simple way to run it:

```bash
curl -sS http://127.0.0.1:42617/agent \
  -H 'content-type: application/json' \
  -d @- <<'JSON'
{"message":"Use task_plan first because this request is multi-step. Then complete the plan end-to-end using real tools: create a directory named rust_kernel in the workspace, run pwd and ls -d rust_kernel to verify it exists, delete the directory, and answer with the verification output plus whether cleanup succeeded. Do not stop after planning."}
JSON
```

Pass criteria:

- first turn creates a `task_plan`
- later turns emit real tool calls
- final answer includes verification output and cleanup status
- the model does not loop on the same tool and does not ask for a `plan_id`

## Rollback

If a redeploy regresses runtime behavior:

1. return to the previous known-good commit
2. redeploy with the same mode as before
3. keep the existing named volume in place
4. rerun the acceptance smoke before declaring recovery complete
