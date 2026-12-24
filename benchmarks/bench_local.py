#!/usr/bin/env python3
"""
Local high-concurrency benchmark for APICloud (Rust release binary + local PG 19 + Redis 8).
Measures:
  1. 100 / 500 concurrent `/v1/models` (L1/L2 cached control-plane throughput)
  2. 100 / 500 concurrent `/v1/responses` non-stream (full auth -> Lua admit -> scheduler -> upstream -> Lua settle -> batcher)
  3. 500 concurrent long-lived SSE streams + RSS memory before/during/after jemalloc decay
  4. Redis `INFO commandstats` exact RTT/call count per gateway request

SAFETY: Always runs against local 127.0.0.1 ONLY; never target production hosts.
"""
import asyncio
import json
import os
import resource
import signal
import statistics
import subprocess
import sys
import time
import urllib.request
from aiohttp import web, ClientSession, TCPConnector


async def start_mock_openai(port: int):
    async def handle_responses(request: web.Request):
        data = await request.json()
        if data.get("stream"):
            resp = web.StreamResponse(
                status=200,
                headers={"Content-Type": "text/event-stream", "Cache-Control": "no-cache"},
            )
            await resp.prepare(request)
            await resp.write(
                b'event: response.created\ndata: {"type":"response.created","response":{"id":"resp_bench"}}\n\n'
            )
            hold_ms = int(data.get("metadata", {}).get("hold_ms", 0))
            if hold_ms > 0:
                await asyncio.sleep(hold_ms / 1000.0)
            await resp.write(
                b'event: response.output_text.delta\ndata: {"type":"response.output_text.delta","delta":"ok"}\n\n'
            )
            await resp.write(
                b'event: response.completed\ndata: {"type":"response.completed","response":{"id":"resp_bench","usage":{"input_tokens":100,"output_tokens":20,"input_tokens_details":{"cached_tokens":10}}}}\n\n'
            )
            await resp.write(b"data: [DONE]\n\n")
            await resp.write_eof()
            return resp
        return web.json_response(
            {
                "id": "resp_bench_sync",
                "object": "response",
                "status": "completed",
                "model": data.get("model", "gpt-5.3-codex"),
                "output": [
                    {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "ok"}],
                    }
                ],
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "input_tokens_details": {"cached_tokens": 10},
                },
            }
        )

    async def handle_models(_request: web.Request):
        return web.json_response(
            {
                "object": "list",
                "data": [
                    {"id": "gpt-5.3-codex", "object": "model", "owned_by": "openai"},
                    {"id": "gpt-4o", "object": "model", "owned_by": "openai"},
                ],
            }
        )

    app = web.Application()
    app.router.add_post("/v1/responses", handle_responses)
    app.router.add_get("/v1/models", handle_models)
    runner = web.AppRunner(app, access_log=None)
    await runner.setup()
    site = web.TCPSite(runner, "127.0.0.1", port)
    await site.start()
    return runner


def get_rss_mb(pid: int) -> float:
    out = subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], text=True).strip()
    return int(out) / 1024.0


def redis_cmd(args):
    out = subprocess.check_output(
        ["docker", "exec", "apicloud-dev-redis", "redis-cli", "-a", "apicloud_dev_redis_pass", "--no-auth-warning"]
        + args,
        env={**os.environ, "DOCKER_HOST": f"unix://{os.path.expanduser('~')}/.colima/default/docker.sock"},
        text=True,
    )
    return out


def parse_redis_calls(info_text: str) -> dict:
    stats = {}
    for line in info_text.splitlines():
        if line.startswith("cmdstat_"):
            k, rest = line.split(":", 1)
            for kv in rest.split(","):
                if kv.startswith("calls="):
                    stats[k.replace("cmdstat_", "")] = int(kv.split("=")[1])
    return stats


async def run_load(session: ClientSession, method: str, url: str, headers: dict, payload, total: int, concurrency: int):
    sem = asyncio.Semaphore(concurrency)
    latencies = []
    ok = 0
    err = 0

    async def worker():
        nonlocal ok, err
        async with sem:
            t0 = time.perf_counter()
            try:
                async with session.request(method, url, headers=headers, json=payload) as resp:
                    await resp.read()
                    if resp.status == 200:
                        ok += 1
                    else:
                        err += 1
            except Exception:
                err += 1
            latencies.append((time.perf_counter() - t0) * 1000.0)

    t_start = time.perf_counter()
    await asyncio.gather(*(worker() for _ in range(total)))
    elapsed = time.perf_counter() - t_start
    latencies.sort()
    p50 = latencies[int(len(latencies) * 0.50)] if latencies else 0
    p95 = latencies[int(len(latencies) * 0.95)] if latencies else 0
    p99 = latencies[int(len(latencies) * 0.99)] if latencies else 0
    return {
        "total": total,
        "concurrency": concurrency,
        "ok": ok,
        "err": err,
        "elapsed_s": round(elapsed, 3),
        "qps": round(ok / elapsed, 1) if elapsed > 0 else 0,
        "p50_ms": round(p50, 2),
        "p95_ms": round(p95, 2),
        "p99_ms": round(p99, 2),
    }


async def main():
    mock_port = 19091
    api_port = 19090
    bin_path = os.path.abspath("backend/target/release/apicloud")
    if not os.path.exists(bin_path):
        print(f"Release binary missing at {bin_path}; run cargo build --release first", file=sys.stderr)
        sys.exit(1)

    mock_runner = await start_mock_openai(mock_port)

    env = {
        **os.environ,
        "SERVER_HOST": "127.0.0.1",
        "SERVER_PORT": str(api_port),
        "DATABASE_URL": "postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud",
        "REDIS_URL": "redis://:apicloud_dev_redis_pass@127.0.0.1:6389/0",
        "ADMIN_EMAIL": "admin@test.local",
        "ADMIN_PASSWORD": "AdminPassword123!",
        "STATIC_DIR": os.path.abspath("frontend/dist"),
        "RUST_LOG": "warn",
        "MALLOC_CONF": "dirty_decay_ms:3000,muzzy_decay_ms:3000",
    }
    proc = subprocess.Popen([bin_path], env=env)
    try:
        # Wait for healthcheck
        base = f"http://127.0.0.1:{api_port}"
        for _ in range(50):
            try:
                with urllib.request.urlopen(f"{base}/health", timeout=1) as r:
                    if r.status == 200:
                        break
            except Exception:
                await asyncio.sleep(0.1)

        connector = TCPConnector(limit=600)
        async with ClientSession(connector=connector) as session:
            # Login as admin and provision high-concurrency benchmark account & key
            async with session.post(
                f"{base}/api/v1/auth/login",
                json={"email": "admin@test.local", "password": "AdminPassword123!"},
            ) as r:
                tok = (await r.json())["token"]
            admin_h = {"Authorization": f"Bearer {tok}"}

            # Create dedicated benchmark group + high-concurrency mock account + API key
            async with session.post(
                f"{base}/api/v1/admin/groups",
                headers=admin_h,
                json={"name": f"BenchPool-{int(time.time())}", "rate_multiplier": "1.0"},
            ) as r:
                gid = (await r.json())["id"]

            async with session.post(
                f"{base}/api/v1/admin/accounts",
                headers=admin_h,
                json={
                    "name": f"bench-mock-{int(time.time())}",
                    "auth_type": "apikey",
                    "credentials": {"api_key": "sk-bench-mock", "base_url": f"http://127.0.0.1:{mock_port}"},
                    "priority": 1,
                    "concurrency": 500,
                    "group_ids": [gid],
                },
            ) as r:
                assert r.status == 200

            # Raise admin concurrency to 600 for benchmark
            async with session.get(f"{base}/api/v1/auth/me", headers=admin_h) as r:
                admin_uid = (await r.json())["id"]
            async with session.put(
                f"{base}/api/v1/admin/users/{admin_uid}/quota",
                headers=admin_h,
                json={"quota_limit_5h": None, "quota_limit_1d": None, "quota_limit_7d": None, "concurrency_limit": 600},
            ) as r:
                assert r.status == 200

            async with session.post(
                f"{base}/api/v1/me/keys",
                headers=admin_h,
                json={"name": "bench-key", "group_id": gid},
            ) as r:
                ak = (await r.json())["key"]

            ak_h = {"Authorization": f"Bearer {ak}", "User-Agent": "OpenAI/Python 1.66.0"}
            # Warm caches once
            async with session.get(f"{base}/v1/models", headers=ak_h) as r:
                assert r.status == 200
            async with session.post(
                f"{base}/v1/responses",
                headers=ak_h,
                json={"model": "gpt-5.3-codex", "stream": False, "input": "warmup"},
            ) as r:
                assert r.status == 200

            rss_idle = get_rss_mb(proc.pid)
            results = {"rss_idle_mb": round(rss_idle, 2)}

            # 1. /v1/models @ 100 & 500 concurrency
            results["models_c100"] = await run_load(session, "GET", f"{base}/v1/models", ak_h, None, 2000, 100)
            results["models_c500"] = await run_load(session, "GET", f"{base}/v1/models", ak_h, None, 5000, 500)

            # 2. /v1/responses non-stream @ 100 & 500 concurrency + Redis RTT count
            redis_cmd(["CONFIG", "RESETSTAT"])
            results["responses_sync_c100"] = await run_load(
                session,
                "POST",
                f"{base}/v1/responses",
                ak_h,
                {"model": "gpt-5.3-codex", "stream": False, "input": "hello"},
                1000,
                100,
            )
            stats_after_1000 = parse_redis_calls(redis_cmd(["INFO", "commandstats"]))
            evalsha_calls = stats_after_1000.get("evalsha", 0) + stats_after_1000.get("eval", 0)
            results["redis_lua_calls_per_req"] = round(evalsha_calls / 1000.0, 2)
            results["redis_cmdstats_sample"] = stats_after_1000

            results["responses_sync_c500"] = await run_load(
                session,
                "POST",
                f"{base}/v1/responses",
                ak_h,
                {"model": "gpt-5.3-codex", "stream": False, "input": "hello"},
                2000,
                500,
            )

            # 3. 500 concurrent SSE streams (held 1.5s simultaneously) + RSS peak & post-decay
            sse_task = asyncio.create_task(
                run_load(
                    session,
                    "POST",
                    f"{base}/v1/responses",
                    ak_h,
                    {"model": "gpt-5.3-codex", "stream": True, "input": "sse", "metadata": {"hold_ms": 1500}},
                    500,
                    500,
                )
            )
            await asyncio.sleep(0.8)
            rss_peak_sse = get_rss_mb(proc.pid)
            results["sse_c500"] = await sse_task
            results["rss_peak_500_sse_mb"] = round(rss_peak_sse, 2)

            # Wait for jemalloc dirty_decay_ms + muzzy_decay_ms
            await asyncio.sleep(6.5)
            results["rss_post_decay_mb"] = round(get_rss_mb(proc.pid), 2)

            print(json.dumps(results, indent=2))
    finally:
        proc.send_signal(signal.SIGTERM)
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        await mock_runner.cleanup()


if __name__ == "__main__":
    asyncio.run(main())
