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
    container = os.environ.get("BENCH_REDIS_CONTAINER", "apicloud-dev-redis")
    redis_pass = os.environ.get("BENCH_REDIS_PASSWORD", "apicloud_dev_redis_pass")
    cmd = ["docker", "exec", "-e", f"REDISCLI_AUTH={redis_pass}", container, "redis-cli"] + args
    env = dict(os.environ)
    if "DOCKER_HOST" not in env:
        colima_sock = os.path.expanduser("~/.colima/default/docker.sock")
        if os.path.exists(colima_sock):
            env["DOCKER_HOST"] = f"unix://{colima_sock}"
    return subprocess.check_output(cmd, env=env, text=True)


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
    ok_latencies = []
    err_latencies = []
    ok = 0
    err = 0

    async def worker():
        nonlocal ok, err
        async with sem:
            t0 = time.perf_counter()
            succeeded = False
            try:
                async with session.request(method, url, headers=headers, json=payload) as resp:
                    await resp.read()
                    if resp.status == 200:
                        ok += 1
                        succeeded = True
                    else:
                        err += 1
            except Exception:
                err += 1
            dur_ms = (time.perf_counter() - t0) * 1000.0
            if succeeded:
                ok_latencies.append(dur_ms)
            else:
                err_latencies.append(dur_ms)

    t_start = time.perf_counter()
    await asyncio.gather(*(worker() for _ in range(total)))
    elapsed = time.perf_counter() - t_start
    ok_latencies.sort()
    p50 = ok_latencies[int(len(ok_latencies) * 0.50)] if ok_latencies else 0
    p95 = ok_latencies[int(len(ok_latencies) * 0.95)] if ok_latencies else 0
    p99 = ok_latencies[int(len(ok_latencies) * 0.99)] if ok_latencies else 0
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
        "err_avg_ms": round(sum(err_latencies) / len(err_latencies), 2) if err_latencies else 0,
    }


def assert_isolated_bench_targets(db_url: str, redis_url: str):
    from urllib.parse import urlparse

    for label, raw in (("BENCH_DATABASE_URL", db_url), ("BENCH_REDIS_URL", redis_url)):
        host = (urlparse(raw).hostname or "").lower()
        if host not in ("127.0.0.1", "localhost", "::1"):
            raise SystemExit(f"Refusing to run benchmark against non-local {label} host '{host}'")

    db_name = db_url.rsplit("/", 1)[-1].split("?", 1)[0]
    if not db_name or db_name == "apicloud":
        raise SystemExit(f"Refusing to run benchmark against default database '{db_name}'; use an isolated BENCH_DATABASE_URL (e.g. .../apicloud_bench)")
    redis_db = redis_url.rsplit("/", 1)[-1].split("?", 1)[0]
    if not redis_db or redis_db == "0":
        raise SystemExit(f"Refusing to run benchmark against Redis DB '{redis_db}'; use an isolated BENCH_REDIS_URL (e.g. .../14)")


async def main():
    mock_port = 19091
    api_port = 19090
    bin_path = os.path.abspath("backend/target/release/apicloud")
    if not os.path.exists(bin_path):
        print(f"Release binary missing at {bin_path}; run cargo build --release first", file=sys.stderr)
        sys.exit(1)

    db_url = os.environ.get(
        "BENCH_DATABASE_URL",
        "postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud_bench",
    )
    redis_url = os.environ.get(
        "BENCH_REDIS_URL",
        "redis://:apicloud_dev_redis_pass@127.0.0.1:6389/14",
    )
    assert_isolated_bench_targets(db_url, redis_url)

    mock_runner = await start_mock_openai(mock_port)

    env = {
        **os.environ,
        "SERVER_HOST": "127.0.0.1",
        "SERVER_PORT": str(api_port),
        "DATABASE_URL": db_url,
        "REDIS_URL": redis_url,
        "ADMIN_EMAIL": "admin@test.local",
        "ADMIN_PASSWORD": "AdminPassword123!",
        "STATIC_DIR": os.path.abspath("frontend/dist"),
        "APICLOUD_ALLOW_PRIVATE_UPSTREAM": "1",
        "RUST_LOG": "warn",
        "_RJEM_MALLOC_CONF": "dirty_decay_ms:3000,muzzy_decay_ms:3000",
    }
    proc = subprocess.Popen([bin_path], env=env)
    created_gid = None
    created_aid = None
    created_kid = None
    admin_uid = None
    prev_admin_conc = 100
    admin_h = None
    base = f"http://127.0.0.1:{api_port}"
    try:
        # Wait for healthcheck and fail fast if server does not become ready (R2-254)
        ready = False
        for _ in range(80):
            if proc.poll() is not None:
                raise SystemExit(f"apicloud exited prematurely with code {proc.returncode}")
            try:
                with urllib.request.urlopen(f"{base}/health", timeout=1) as r:
                    if r.status == 200:
                        ready = True
                        break
            except Exception:
                await asyncio.sleep(0.1)
        if not ready:
            raise SystemExit("Timed out waiting for apicloud /health endpoint to become ready")

        connector = TCPConnector(limit=600)
        async with ClientSession(connector=connector) as session:
            async with session.post(
                f"{base}/api/v1/auth/login",
                json={"email": "admin@test.local", "password": "AdminPassword123!"},
            ) as r:
                assert r.status == 200, await r.text()
                tok = (await r.json())["token"]
            admin_h = {"Authorization": f"Bearer {tok}"}

            async with session.post(
                f"{base}/api/v1/admin/groups",
                headers=admin_h,
                json={"name": f"BenchPool-{int(time.time())}", "rate_multiplier": "1.0"},
            ) as r:
                assert r.status == 200, await r.text()
                created_gid = (await r.json())["id"]

            async with session.post(
                f"{base}/api/v1/admin/accounts",
                headers=admin_h,
                json={
                    "name": f"bench-mock-{int(time.time())}",
                    "auth_type": "apikey",
                    "credentials": {"api_key": "sk-bench-mock", "base_url": f"http://127.0.0.1:{mock_port}"},
                    "priority": 1,
                    "concurrency": 500,
                    "group_ids": [created_gid],
                },
            ) as r:
                assert r.status == 200, await r.text()
                created_aid = (await r.json())["id"]

            async with session.get(f"{base}/api/v1/auth/me", headers=admin_h) as r:
                me = await r.json()
                admin_uid = me["id"]
                prev_admin_conc = me.get("concurrency_limit", 100)
            async with session.put(
                f"{base}/api/v1/admin/users/{admin_uid}/quota",
                headers=admin_h,
                json={"quota_limit_5h": None, "quota_limit_1d": None, "quota_limit_7d": None, "concurrency_limit": 600},
            ) as r:
                assert r.status == 200, await r.text()

            async with session.post(
                f"{base}/api/v1/me/keys",
                headers=admin_h,
                json={"name": "bench-key", "group_id": created_gid},
            ) as r:
                assert r.status == 200, await r.text()
                k_json = await r.json()
                ak = k_json["key"]
                created_kid = k_json["id"]

            ak_h = {"Authorization": f"Bearer {ak}", "User-Agent": "OpenAI/Python 1.66.0"}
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

            results["models_c100"] = await run_load(session, "GET", f"{base}/v1/models", ak_h, None, 2000, 100)
            results["models_c500"] = await run_load(session, "GET", f"{base}/v1/models", ak_h, None, 5000, 500)

            # Use before/after INFO commandstats delta instead of global CONFIG RESETSTAT (R2-254)
            stats_before = parse_redis_calls(redis_cmd(["INFO", "commandstats"]))
            results["responses_sync_c100"] = await run_load(
                session,
                "POST",
                f"{base}/v1/responses",
                ak_h,
                {"model": "gpt-5.3-codex", "stream": False, "input": "hello"},
                1000,
                100,
            )
            stats_after = parse_redis_calls(redis_cmd(["INFO", "commandstats"]))
            delta_stats = {
                k: stats_after.get(k, 0) - stats_before.get(k, 0)
                for k in stats_after
                if stats_after.get(k, 0) - stats_before.get(k, 0) > 0
            }
            evalsha_calls = delta_stats.get("evalsha", 0) + delta_stats.get("eval", 0)
            results["redis_lua_calls_per_req"] = round(evalsha_calls / 1000.0, 2)
            results["redis_cmdstats_delta"] = delta_stats

            results["responses_sync_c500"] = await run_load(
                session,
                "POST",
                f"{base}/v1/responses",
                ak_h,
                {"model": "gpt-5.3-codex", "stream": False, "input": "hello"},
                2000,
                500,
            )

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

            await asyncio.sleep(6.5)
            results["rss_post_decay_mb"] = round(get_rss_mb(proc.pid), 2)

            print(json.dumps(results, indent=2))

            # Clean up benchmark artifacts & restore admin concurrency (R2-254)
            if created_kid is not None:
                await session.delete(f"{base}/api/v1/admin/keys/{created_kid}", headers=admin_h)
            if created_aid is not None:
                await session.delete(f"{base}/api/v1/admin/accounts/{created_aid}", headers=admin_h)
            if created_gid is not None:
                await session.delete(f"{base}/api/v1/admin/groups/{created_gid}", headers=admin_h)
            if admin_uid is not None:
                await session.put(
                    f"{base}/api/v1/admin/users/{admin_uid}/quota",
                    headers=admin_h,
                    json={"concurrency_limit": prev_admin_conc},
                )
    finally:
        proc.send_signal(signal.SIGTERM)
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        await mock_runner.cleanup()


if __name__ == "__main__":
    asyncio.run(main())
