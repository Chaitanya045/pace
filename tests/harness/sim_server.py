#!/usr/bin/env python3
"""Faithful T3 Code v2 coordinator-thread WS + speech cloud simulator for PACE.

Implements:
- Auth ticket exchange: POST /api/auth/websocket-ticket/rpc -> GET /ws?wsTicket=<ticket>
- @effect/rpc framing: Request / Ack / Interrupt / Ping <-> Chunk / Exit.exit / Pong
- Strict per-stream Ack credit backpressure (--strict-ack)
- orchestration.subscribeShell (kind discriminator, nested ev.snapshot, minimal FKe pendingRuntimeRequest)
- orchestration.subscribeThread (acceptTextDeltas: true, reasoning/commentary/final_answer, UTF-16 offset deltas)
- orchestration.getThreadProjection (full approval_request turnItems hydration)
- orchestration.launchThread (reuseExistingThread, initialMessage, coordinator count tracking)
- orchestration.dispatchCommand (v2 message.dispatch, run.interrupt, thread.stop, runtime-request.respond, thread.model-selection.set)
- T3 local voice mock endpoints (/api/voice/*)
- Cloud speech sim endpoints (/cloud-sim/deepgram-stt, /cloud-sim/deepgram-tts,
  /cloud-sim/deepgram/v1/speak, /cloud-sim/inworld/tts/ws, /cloud-sim/groq/stt,
  /cloud-sim/opencode-go/stt, /cloud-sim/openrouter/audio/*, /cloud-sim/openai-tts)
- Control endpoints: /sim/reset, /sim/config, /sim/trigger, /sim/state
"""
from __future__ import annotations

import argparse
import asyncio
import json
import math
import struct
import time
import uuid
import wave
from io import BytesIO
from typing import Any

from aiohttp import WSMsgType, web

AUTH_TOKEN = "test-token"
REQUIRED_DISPATCH_KEYS = {
    "commandId",
    "threadId",
    "messageId",
    "text",
    "attachments",
    "createdBy",
    "creationSource",
    "dispatchMode",
}
RATES = {
    "deepgram_nova_per_min": 0.0043,
    "openai_tts_per_1m_chars": 15.00,
    "inworld_tts_per_1m_chars": 15.00,
}


def now_iso() -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def utf16_len(s: str) -> int:
    return len(s.encode("utf-16-le")) // 2


def make_sine_pcm16(duration_s: float = 0.6, sr: int = 24000, freq: float = 440.0) -> bytes:
    n = int(duration_s * sr)
    samples = bytearray(n * 2)
    for i in range(n):
        v = int(8000 * math.sin(2.0 * math.pi * freq * i / sr))
        struct.pack_into("<h", samples, i * 2, v)
    return bytes(samples)


def make_sine_wav(duration_s: float = 0.6, sr: int = 24000, freq: float = 440.0) -> bytes:
    pcm = make_sine_pcm16(duration_s, sr, freq)
    buf = BytesIO()
    with wave.open(buf, "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sr)
        wf.writeframes(pcm)
    return buf.getvalue()


def initial_projects() -> list[dict[str, Any]]:
    return [
        {"id": "proj-web", "title": "web-app", "workspaceRoot": "/sim/web-app"},
        {"id": "proj-api", "title": "api-server", "workspaceRoot": "/sim/api-server"},
        {"id": "proj-docs", "title": "docs", "workspaceRoot": "/sim/docs"},
        {"id": "proj-pace", "title": "PACE Voice", "workspaceRoot": "/sim/pace-voice"},
    ]


def initial_threads() -> list[dict[str, Any]]:
    ts = now_iso()
    return [
        {
            "id": "thr-web-auth",
            "projectId": "proj-web",
            "title": "Auth Refresh",
            "branch": "fix/auth-refresh",
            "status": "completed",
            "lastError": None,
            "pendingRuntimeRequest": None,
            "latestVisibleMessage": {
                "id": "msg-w1",
                "role": "assistant",
                "text": "Token refresh retry loop fixed and all 24 auth unit tests passed.",
                "updatedAt": ts,
            },
            "archivedAt": None,
            "deletedAt": None,
            "updatedAt": ts,
        },
        {
            "id": "thr-api-auth",
            "projectId": "proj-api",
            "title": "Auth Middleware",
            "branch": "feat/auth-middleware",
            "status": "running",
            "lastError": None,
            "pendingRuntimeRequest": None,
            "latestVisibleMessage": {
                "id": "msg-w2",
                "role": "assistant",
                "text": "Updating JWT expiry validation middleware.",
                "updatedAt": ts,
            },
            "archivedAt": None,
            "deletedAt": None,
            "updatedAt": ts,
        },
        {
            "id": "thr-frontend",
            "projectId": "proj-web",
            "title": "Frontend UI",
            "branch": "fix/button-safari",
            "status": "idle",
            "lastError": None,
            "pendingRuntimeRequest": None,
            "latestVisibleMessage": {
                "id": "msg-w3",
                "role": "assistant",
                "text": "Waiting for next frontend instruction.",
                "updatedAt": ts,
            },
            "archivedAt": None,
            "deletedAt": None,
            "updatedAt": ts,
        },
        {
            "id": "thr-deploy",
            "projectId": "proj-web",
            "title": "Deploy Script",
            "branch": "chore/deploy",
            "status": "running",
            "lastError": None,
            "pendingRuntimeRequest": None,
            "latestVisibleMessage": {
                "id": "msg-w4",
                "role": "assistant",
                "text": "Preparing production web-app build.",
                "updatedAt": ts,
            },
            "archivedAt": None,
            "deletedAt": None,
            "updatedAt": ts,
        },
        {
            "id": "thr-docs",
            "projectId": "proj-docs",
            "title": "Docs Site",
            "branch": "docs/api-guide",
            "status": "running",
            "lastError": None,
            "pendingRuntimeRequest": None,
            "latestVisibleMessage": {
                "id": "msg-w5",
                "role": "assistant",
                "text": "Checking broken links in API reference.",
                "updatedAt": ts,
            },
            "archivedAt": None,
            "deletedAt": None,
            "updatedAt": ts,
        },
    ]


class StreamSub:
    def __init__(
        self,
        ws: web.WebSocketResponse,
        req_id: str,
        kind: str,
        thread_id: str | None = None,
        accept_text_deltas: bool = False,
        initial_credits: int = 2,
    ) -> None:
        self.ws = ws
        self.req_id = req_id
        self.kind = kind  # "shell" | "thread"
        self.thread_id = thread_id
        self.accept_text_deltas = accept_text_deltas
        self.credits = initial_credits
        self.ack_event = asyncio.Event()
        self.closed = False
        self.queue: asyncio.Queue[dict[str, Any]] = asyncio.Queue()
        self.pump_task: asyncio.Task[None] | None = None


class ActiveRun:
    def __init__(self, run_id: str, thread_id: str, prompt: str) -> None:
        self.run_id = run_id
        self.thread_id = thread_id
        self.prompt = prompt
        self.steered_prompt: str | None = None
        self.steer_event = asyncio.Event()
        self.cancel_event = asyncio.Event()
        self.task: asyncio.Task[None] | None = None


class SimState:
    def __init__(self, default_strict_ack: bool = True) -> None:
        self.default_strict_ack = default_strict_ack
        self.tickets: set[str] = set()
        self.all_ws: set[web.WebSocketResponse] = set()
        self.shell_subs: dict[tuple[int, str], StreamSub] = {}
        self.thread_subs: dict[tuple[int, str], StreamSub] = {}
        self.active_runs: dict[str, ActiveRun] = {}
        self.synthesis_tokens: dict[str, bytes] = {}
        self.reset()

    def reset(self) -> None:
        for run in list(self.active_runs.values()):
            run.cancel_event.set()
            if run.task and not run.task.done():
                run.task.cancel()
        self.active_runs.clear()

        self.seq = 1
        self.config: dict[str, Any] = {
            "ttft_ms": 120,
            "tool_call_ms": 100,
            "chunk_interval_ms": 20,
            "emit_reasoning": True,
            "emit_commentary": True,
            "strict_ack": self.default_strict_ack,
        }
        self.projects = initial_projects()
        self.threads: dict[str, dict[str, Any]] = {t["id"]: t for t in initial_threads()}
        self.thread_messages: dict[str, list[dict[str, Any]]] = {tid: [] for tid in self.threads}
        self.thread_turn_items: dict[str, list[dict[str, Any]]] = {tid: [] for tid in self.threads}
        self.thread_runtime_requests: dict[str, list[dict[str, Any]]] = {tid: [] for tid in self.threads}
        self.thread_runs: dict[str, list[dict[str, Any]]] = {tid: [] for tid in self.threads}
        self.seen_command_ids: set[str] = set()
        self.coordinator_threads_created: list[str] = []
        self.launched_threads: list[dict[str, Any]] = []
        self.commands_log: list[dict[str, Any]] = []
        self.runtime_responses: list[dict[str, Any]] = []
        self.hydrated_projections: list[str] = []
        self.ack_counts: dict[str, int] = {"shell": 0, "thread": 0}
        self.missing_ack_waits = 0
        self.interrupt_counts = 0
        self.steer_counts = 0
        self.protocol_violations: list[str] = []
        self.approval_seq = 0
        self.cloud_usage: dict[str, Any] = {
            "deepgram_audio_in_sec": 0.0,
            "tts_chars": 0,
            "estimated_cost_usd": 0.0,
        }

    def next_seq(self) -> int:
        self.seq += 1
        return self.seq

    def shell_thread(self, tid: str) -> dict[str, Any]:
        t = self.threads[tid]
        out = dict(t)
        # Enforce real T3 Code v2 FKe minimalism: NO detail/prompt/options on shell events.
        pr = t.get("pendingRuntimeRequest")
        if pr:
            out["pendingRuntimeRequest"] = {
                "id": pr["id"],
                "kind": pr["kind"],
                "createdAt": pr["createdAt"],
                "blocking": True,
            }
        return out

    def shell_snapshot(self) -> dict[str, Any]:
        return {
            "schemaVersion": 1,
            "snapshotSequence": self.seq,
            "projects": self.projects,
            "threads": [self.shell_thread(tid) for tid in self.threads],
            "archivedThreads": [],
        }

    def thread_projection(self, tid: str, fields: list[str] | None = None) -> dict[str, Any]:
        proj = {
            "thread": self.threads.get(tid),
            "runs": self.thread_runs.get(tid, []),
            "runtimeRequests": self.thread_runtime_requests.get(tid, []),
            "messages": self.thread_messages.get(tid, []),
            "plans": [],
            "turnItems": self.thread_turn_items.get(tid, []),
            "visibleTurnItems": self.thread_turn_items.get(tid, []),
        }
        if fields:
            return {k: v for k, v in proj.items() if k in fields or k == "thread"}
        return proj

    def start_sub_pump(self, sub: StreamSub) -> None:
        async def pump() -> None:
            try:
                while not sub.closed and not sub.ws.closed:
                    item = await sub.queue.get()
                    if sub.closed or sub.ws.closed:
                        break
                    if self.config.get("strict_ack", True):
                        while sub.credits <= 0 and not sub.closed and not sub.ws.closed:
                            self.missing_ack_waits += 1
                            sub.ack_event.clear()
                            try:
                                await asyncio.wait_for(sub.ack_event.wait(), timeout=5.0)
                            except asyncio.TimeoutError:
                                self.protocol_violations.append(
                                    f"strict_ack_timeout:{sub.kind}:{sub.req_id}"
                                )
                                return
                        sub.credits -= 1
                    await sub.ws.send_json({
                        "_tag": "Chunk",
                        "requestId": sub.req_id,
                        "values": [item],
                    })
            except asyncio.CancelledError:
                pass
            except Exception:
                sub.closed = True

        sub.pump_task = asyncio.create_task(pump())

    async def enqueue_shell(self, item: dict[str, Any]) -> None:
        for key, sub in list(self.shell_subs.items()):
            if sub.closed or sub.ws.closed:
                self.shell_subs.pop(key, None)
                continue
            await sub.queue.put(item)

    async def enqueue_thread(self, tid: str, item: dict[str, Any]) -> None:
        for key, sub in list(self.thread_subs.items()):
            if sub.closed or sub.ws.closed:
                self.thread_subs.pop(key, None)
                continue
            if sub.thread_id == tid:
                await sub.queue.put(item)

    async def emit_text_stream(
        self,
        tid: str,
        rid: str,
        mid: str,
        item_id: str,
        text: str,
        run: ActiveRun,
        phase: str = "final_answer",
        target_type: str = "assistant_message",
    ) -> bool:
        chunk_ms = max(5, int(self.config.get("chunk_interval_ms", 20)))
        words = text.split(" ")
        groups = [" ".join(words[i:i + 4]) for i in range(0, len(words), 4)]
        if not groups:
            return True

        if target_type == "assistant_message":
            seq = self.next_seq()
            await self.enqueue_thread(tid, {
                "kind": "event",
                "sequence": seq,
                "event": {
                    "id": f"ev-{seq}",
                    "threadId": tid,
                    "runId": rid,
                    "type": "message.updated",
                    "occurredAt": now_iso(),
                    "payload": {
                        "id": mid,
                        "threadId": tid,
                        "runId": rid,
                        "role": "assistant",
                        "text": "",
                        "streaming": True,
                    },
                },
            })
            seq = self.next_seq()
            await self.enqueue_thread(tid, {
                "kind": "event",
                "sequence": seq,
                "event": {
                    "id": f"ev-{seq}",
                    "threadId": tid,
                    "runId": rid,
                    "type": "turn-item.updated",
                    "occurredAt": now_iso(),
                    "payload": {
                        "id": item_id,
                        "type": "assistant_message",
                        "phase": phase,
                        "messageId": mid,
                        "text": "",
                        "streaming": True,
                    },
                },
            })
        else:
            seq = self.next_seq()
            await self.enqueue_thread(tid, {
                "kind": "event",
                "sequence": seq,
                "event": {
                    "id": f"ev-{seq}",
                    "threadId": tid,
                    "runId": rid,
                    "type": "turn-item.updated",
                    "occurredAt": now_iso(),
                    "payload": {
                        "id": item_id,
                        "type": target_type,
                        "text": "",
                        "streaming": True,
                    },
                },
            })

        offset = 0
        acc = ""
        for idx, g in enumerate(groups):
            if run.cancel_event.is_set() or run.steer_event.is_set():
                return False
            piece = g if idx == 0 else f" {g}"
            is_done = idx == len(groups) - 1
            seq = self.next_seq()
            for key, sub in list(self.thread_subs.items()):
                if sub.closed or sub.ws.closed:
                    self.thread_subs.pop(key, None)
                    continue
                if sub.thread_id != tid:
                    continue
                if sub.accept_text_deltas:
                    if target_type == "assistant_message":
                        frame: dict[str, Any] = {
                            "kind": "text-delta",
                            "sequence": seq,
                            "target": "message",
                            "id": mid,
                            "mirrorItemId": item_id,
                            "phase": phase,
                            "offset": offset,
                            "chunk": piece,
                            "occurredAt": now_iso(),
                        }
                    else:
                        frame = {
                            "kind": "text-delta",
                            "sequence": seq,
                            "target": "turn-item",
                            "id": item_id,
                            "offset": offset,
                            "chunk": piece,
                            "occurredAt": now_iso(),
                        }
                    if is_done:
                        frame["done"] = True
                    await sub.queue.put(frame)
                else:
                    await sub.queue.put({
                        "kind": "event",
                        "sequence": seq,
                        "event": {
                            "id": f"ev-{seq}",
                            "threadId": tid,
                            "runId": rid,
                            "type": "message.updated" if target_type == "assistant_message" else "turn-item.updated",
                            "occurredAt": now_iso(),
                            "payload": {
                                "id": mid if target_type == "assistant_message" else item_id,
                                "type": target_type,
                                "phase": phase if target_type == "assistant_message" else None,
                                "role": "assistant" if target_type == "assistant_message" else None,
                                "text": acc + piece,
                                "streaming": not is_done,
                            },
                        },
                    })
            acc += piece
            offset += utf16_len(piece)
            if not is_done:
                await asyncio.sleep(chunk_ms / 1000.0)

        seq = self.next_seq()
        if target_type == "assistant_message":
            msg_rec = {
                "id": mid,
                "threadId": tid,
                "runId": rid,
                "role": "assistant",
                "phase": phase,
                "text": acc,
                "streaming": False,
                "updatedAt": now_iso(),
            }
            self.thread_messages.setdefault(tid, []).append(msg_rec)
            await self.enqueue_thread(tid, {
                "kind": "event",
                "sequence": seq,
                "event": {
                    "id": f"ev-{seq}",
                    "threadId": tid,
                    "runId": rid,
                    "type": "message.updated",
                    "occurredAt": now_iso(),
                    "payload": msg_rec,
                },
            })
        else:
            ti_rec = {
                "id": item_id,
                "type": target_type,
                "text": acc,
                "streaming": False,
            }
            self.thread_turn_items.setdefault(tid, []).append(ti_rec)
            await self.enqueue_thread(tid, {
                "kind": "event",
                "sequence": seq,
                "event": {
                    "id": f"ev-{seq}",
                    "threadId": tid,
                    "runId": rid,
                    "type": "turn-item.updated",
                    "occurredAt": now_iso(),
                    "payload": ti_rec,
                },
            })
        return True

    async def sleep_or_signal(self, ms: int, run: ActiveRun) -> str:
        if ms <= 0:
            if run.cancel_event.is_set():
                return "cancelled"
            if run.steer_event.is_set():
                return "steered"
            return "ok"
        c_task = asyncio.create_task(run.cancel_event.wait())
        s_task = asyncio.create_task(run.steer_event.wait())
        try:
            _, pending = await asyncio.wait(
                [c_task, s_task], timeout=ms / 1000.0, return_when=asyncio.FIRST_COMPLETED
            )
            for p in pending:
                p.cancel()
            if run.cancel_event.is_set():
                return "cancelled"
            if run.steer_event.is_set():
                return "steered"
            return "ok"
        finally:
            for t in (c_task, s_task):
                if not t.done():
                    t.cancel()

    def build_reply(self, prompt: str) -> tuple[str, str]:
        low = prompt.lower()
        # Strip context headers before intent matching so [Recent voice notices: "..."]
        # doesn't hijack subsequent user turns.
        user_part = low
        for line in low.splitlines():
            if (
                not line.startswith("[recent voice notices:")
                and not line.startswith("[already told user:")
                and not line.startswith("[use the pace-voice skill")
            ):
                user_part = line.strip()
        if "skip docs" in user_part and "api-server" in user_part:
            return (
                "Got it, skipping docs now.",
                "Skipped docs. In api-server, Auth Middleware is still updating JWT expiry validation.",
            )
        if "rate limit" in user_part or ("worktree" in user_part and "api" in user_part):
            self.launched_threads.append({
                "projectId": "proj-api",
                "title": "Fix rate limiter",
                "workspaceStrategy": {"type": "worktree"},
                "via": "coordinator-mcp",
            })
            return (
                "Checking auth and starting the API worktree.",
                "Auth Refresh in web-app passed all 24 tests. I started a new worktree thread in api-server to fix the rate limiter.",
            )
        if "frontend" in user_part or "safari" in user_part or "button" in user_part:
            return (
                "Sending that to Frontend UI now.",
                "Sent that to Frontend UI in web-app to rerun the button tests and check mobile Safari.",
            )
        if "api failure" in user_part or "fail" in user_part or "error" in user_part or "deploy" in user_part:
            return (
                "Checking the API failure now.",
                "Auth Middleware in api-server hit a rate limit integration test timeout on port 8080.",
            )
        if "auth" in user_part:
            return (
                "Checking your auth threads now.",
                "Do you mean Auth Refresh in web-app, or Auth Middleware in api-server?",
            )
        return (
            "Checking your threads now.",
            "All tracked projects are accessible. Auth Refresh completed and Auth Middleware is running.",
        )

    async def execute_coordinator_run(self, tid: str, run: ActiveRun) -> None:
        try:
            rid = run.run_id
            seq = self.next_seq()
            run_rec = {"id": rid, "threadId": tid, "status": "running", "createdAt": now_iso()}
            self.thread_runs.setdefault(tid, []).append(run_rec)
            await self.enqueue_thread(tid, {
                "kind": "event",
                "sequence": seq,
                "event": {
                    "id": f"ev-{seq}",
                    "threadId": tid,
                    "runId": rid,
                    "type": "run.created",
                    "occurredAt": now_iso(),
                    "payload": run_rec,
                },
            })

            current_prompt = run.prompt
            while True:
                run.steer_event.clear()
                already_acked = "[already told user:" in current_prompt.lower()
                ttft_ms = int(self.config.get("ttft_ms", 120))
                tool_ms = int(self.config.get("tool_call_ms", 100))

                think_a = min(ttft_ms, 60) if self.config.get("emit_reasoning", True) else ttft_ms
                res = await self.sleep_or_signal(think_a, run)
                if res == "cancelled":
                    await self.finish_run(tid, rid, "interrupted")
                    return
                if res == "steered" and run.steered_prompt:
                    current_prompt = run.steered_prompt
                    run.steered_prompt = None
                    continue

                if self.config.get("emit_reasoning", True):
                    ok = await self.emit_text_stream(
                        tid,
                        rid,
                        f"r-{uuid.uuid4().hex[:8]}",
                        f"ti-r-{uuid.uuid4().hex[:8]}",
                        "INTERNAL_REASONING_DO_NOT_SPEAK checking thread IDs silently.",
                        run,
                        phase="reasoning",
                        target_type="reasoning",
                    )
                    if not ok:
                        if run.cancel_event.is_set():
                            await self.finish_run(tid, rid, "interrupted")
                            return
                        if run.steered_prompt:
                            current_prompt = run.steered_prompt
                            run.steered_prompt = None
                            continue
                    rem = max(0, ttft_ms - think_a)
                    res = await self.sleep_or_signal(rem, run)
                    if res == "cancelled":
                        await self.finish_run(tid, rid, "interrupted")
                        return
                    if res == "steered" and run.steered_prompt:
                        current_prompt = run.steered_prompt
                        run.steered_prompt = None
                        continue

                commentary, final_answer = self.build_reply(current_prompt)

                if self.config.get("emit_commentary", True) and not already_acked:
                    ok = await self.emit_text_stream(
                        tid,
                        rid,
                        f"msg-c-{uuid.uuid4().hex[:8]}",
                        f"ti-c-{uuid.uuid4().hex[:8]}",
                        commentary,
                        run,
                        phase="commentary",
                        target_type="assistant_message",
                    )
                    if not ok:
                        if run.cancel_event.is_set():
                            await self.finish_run(tid, rid, "interrupted")
                            return
                        if run.steered_prompt:
                            current_prompt = run.steered_prompt
                            run.steered_prompt = None
                            continue

                res = await self.sleep_or_signal(tool_ms, run)
                if res == "cancelled":
                    await self.finish_run(tid, rid, "interrupted")
                    return
                if res == "steered" and run.steered_prompt:
                    current_prompt = run.steered_prompt
                    run.steered_prompt = None
                    continue

                ok = await self.emit_text_stream(
                    tid,
                    rid,
                    f"msg-f-{uuid.uuid4().hex[:8]}",
                    f"ti-f-{uuid.uuid4().hex[:8]}",
                    final_answer,
                    run,
                    phase="final_answer",
                    target_type="assistant_message",
                )
                if not ok:
                    if run.cancel_event.is_set():
                        await self.finish_run(tid, rid, "interrupted")
                        return
                    if run.steered_prompt:
                        current_prompt = run.steered_prompt
                        run.steered_prompt = None
                        continue

                await self.finish_run(tid, rid, "completed")
                return
        finally:
            if self.active_runs.get(tid) is run:
                self.active_runs.pop(tid, None)

    async def finish_run(self, tid: str, rid: str, status: str) -> None:
        seq = self.next_seq()
        await self.enqueue_thread(tid, {
            "kind": "event",
            "sequence": seq,
            "event": {
                "id": f"ev-{seq}",
                "threadId": tid,
                "runId": rid,
                "type": "run.updated",
                "occurredAt": now_iso(),
                "payload": {"id": rid, "threadId": tid, "status": status},
            },
        })


def auth_ok(req: web.Request) -> bool:
    return req.headers.get("Authorization", "") == f"Bearer {AUTH_TOKEN}"


def create_app(strict_ack: bool = True) -> web.Application:
    state = SimState(default_strict_ack=strict_ack)
    app = web.Application(client_max_size=16 * 1024 * 1024)
    app["state"] = state

    async def ws_ticket(req: web.Request) -> web.Response:
        if not auth_ok(req):
            return web.json_response({"error": "unauthorized"}, status=401)
        tkt = f"tkt-{uuid.uuid4().hex[:12]}"
        state.tickets.add(tkt)
        return web.json_response({"ticket": tkt, "expiresAt": int(time.time()) + 60})

    async def ws_handler(req: web.Request) -> web.WebSocketResponse:
        if req.query.get("orchestrationProtocol") != "2":
            return web.json_response(
                {
                    "code": "orchestration_protocol_incompatible",
                    "message": "Update this client to one that supports orchestration protocol 2.",
                    "orchestrationProtocolVersion": 2,
                },
                status=426,
            )
        tkt = req.query.get("wsTicket", "")
        if tkt:
            if tkt not in state.tickets:
                return web.Response(status=401, text="invalid wsTicket")
            state.tickets.discard(tkt)
        elif not auth_ok(req):
            return web.Response(status=401, text="unauthorized")

        ws = web.WebSocketResponse(heartbeat=30)
        await ws.prepare(req)
        state.all_ws.add(ws)
        ws_id = id(ws)

        try:
            async for msg in ws:
                if msg.type != WSMsgType.TEXT:
                    continue
                try:
                    data = json.loads(msg.data)
                except json.JSONDecodeError:
                    state.protocol_violations.append("invalid_json_frame")
                    continue
                tag = data.get("_tag")

                if tag == "Ping":
                    await ws.send_json({"_tag": "Pong"})
                    continue

                if tag == "Ack":
                    rid = str(data.get("requestId", ""))
                    key = (ws_id, rid)
                    sub = state.shell_subs.get(key) or state.thread_subs.get(key)
                    if sub:
                        sub.credits += 1
                        sub.ack_event.set()
                        state.ack_counts[sub.kind] = state.ack_counts.get(sub.kind, 0) + 1
                    continue

                if tag == "Interrupt":
                    rid = str(data.get("requestId", ""))
                    key = (ws_id, rid)
                    sub = state.shell_subs.pop(key, None) or state.thread_subs.pop(key, None)
                    if sub:
                        sub.closed = True
                        if sub.pump_task:
                            sub.pump_task.cancel()
                    continue

                if tag != "Request":
                    continue

                req_id = str(data.get("id", ""))
                rpc_tag = str(data.get("tag", ""))
                payload = data.get("payload") or {}

                if rpc_tag == "orchestration.subscribeShell":
                    sub = StreamSub(ws, req_id, "shell")
                    state.shell_subs[(ws_id, req_id)] = sub
                    state.start_sub_pump(sub)
                    await sub.queue.put({"kind": "snapshot", "snapshot": state.shell_snapshot()})
                    if payload.get("requestCompletionMarker"):
                        await sub.queue.put({"kind": "synchronized", "throughSequence": state.seq})
                    continue

                if rpc_tag == "orchestration.subscribeThread":
                    tid = str(payload.get("threadId", ""))
                    accept_deltas = bool(payload.get("acceptTextDeltas", False))
                    if not accept_deltas:
                        state.protocol_violations.append(f"subscribeThread_missing_acceptTextDeltas:{tid}")
                    sub = StreamSub(ws, req_id, "thread", thread_id=tid, accept_text_deltas=accept_deltas)
                    state.thread_subs[(ws_id, req_id)] = sub
                    state.start_sub_pump(sub)
                    await sub.queue.put({
                        "kind": "snapshot",
                        "snapshotSequence": state.seq,
                        "projection": state.thread_projection(tid),
                        "historyCursor": None,
                        "hasMoreHistory": False,
                    })
                    if payload.get("requestCompletionMarker"):
                        await sub.queue.put({"kind": "synchronized"})
                    continue

                if rpc_tag == "server.getConfig":
                    await ws.send_json({
                        "_tag": "Exit",
                        "requestId": req_id,
                        "exit": {
                            "_tag": "Success",
                            "value": {
                                "settings": {
                                    "defaultModelSelection": {
                                        "instanceId": "antigravity",
                                        "model": "gemini-4-neon",
                                        "options": {"thought_level": "low"},
                                    }
                                },
                                "providers": [
                                    {
                                        "instanceId": "antigravity",
                                        "enabled": True,
                                        "availability": "available",
                                        "models": [
                                            {"slug": "gemini-4-neon", "name": "Gemini 4 Neon", "isDefault": True}
                                        ],
                                    }
                                ],
                            },
                        },
                    })
                    continue

                if rpc_tag == "orchestration.getThreadProjection":
                    tid = str(payload.get("threadId", ""))
                    fields = payload.get("fields")
                    state.hydrated_projections.append(tid)
                    await ws.send_json({
                        "_tag": "Exit",
                        "requestId": req_id,
                        "exit": {
                            "_tag": "Success",
                            "value": state.thread_projection(tid, fields),
                        },
                    })
                    continue

                if rpc_tag == "orchestration.launchThread":
                    cmd_id = str(payload.get("commandId", ""))
                    if not cmd_id:
                        state.protocol_violations.append("launchThread_missing_commandId")
                    req_tid = payload.get("threadId")
                    title = str(payload.get("title", "Untitled"))
                    reuse = bool(payload.get("reuseExistingThread", False))
                    init_msg = payload.get("initialMessage")
                    if init_msg is not None and not isinstance(init_msg, dict):
                        state.protocol_violations.append("launchThread_initialMessage_not_object")
                    if "message" in payload:
                        state.protocol_violations.append("launchThread_legacy_message_field")

                    if reuse and (not req_tid or str(req_tid) not in state.threads):
                        await ws.send_json({
                            "_tag": "Exit",
                            "requestId": req_id,
                            "exit": {
                                "_tag": "Failure",
                                "cause": {"message": f"Thread not found: {req_tid}"},
                            },
                        })
                        continue

                    resumed = False
                    target_tid = str(req_tid) if req_tid else f"thr-pace-{uuid.uuid4().hex[:8]}"
                    if reuse and target_tid in state.threads:
                        resumed = True
                    elif target_tid in state.threads and not reuse:
                        target_tid = f"thr-pace-{uuid.uuid4().hex[:8]}"

                    if not resumed:
                        ts = now_iso()
                        thr = {
                            "id": target_tid,
                            "projectId": str(payload.get("projectId", "proj-pace")),
                            "title": title,
                            "branch": None,
                            "status": "idle",
                            "lastError": None,
                            "pendingRuntimeRequest": None,
                            "latestVisibleMessage": None,
                            "modelSelection": payload.get("modelSelection"),
                            "archivedAt": None,
                            "deletedAt": None,
                            "updatedAt": ts,
                        }
                        state.threads[target_tid] = thr
                        state.thread_messages[target_tid] = []
                        state.thread_turn_items[target_tid] = []
                        state.thread_runtime_requests[target_tid] = []
                        state.thread_runs[target_tid] = []
                        if title == "PACE Voice":
                            state.coordinator_threads_created.append(target_tid)
                        seq = state.next_seq()
                        await state.enqueue_shell({
                            "kind": "thread.updated",
                            "sequence": seq,
                            "location": "active",
                            "thread": state.shell_thread(target_tid),
                        })
                    else:
                        seq = state.seq

                    await ws.send_json({
                        "_tag": "Exit",
                        "requestId": req_id,
                        "exit": {
                            "_tag": "Success",
                            "value": {
                                "threadId": target_tid,
                                "projection": state.thread_projection(target_tid),
                                "resumed": resumed,
                                "sequence": seq,
                            },
                        },
                    })
                    continue

                if rpc_tag == "orchestration.dispatchCommand":
                    ctype = str(payload.get("type", ""))
                    cmd_id = str(payload.get("commandId", ""))
                    state.commands_log.append(payload)

                    if ctype == "message.dispatch":
                        missing = sorted(k for k in REQUIRED_DISPATCH_KEYS if k not in payload)
                        if missing:
                            state.protocol_violations.append(f"message.dispatch_missing:{','.join(missing)}")
                            await ws.send_json({
                                "_tag": "Exit",
                                "requestId": req_id,
                                "exit": {"_tag": "Failure", "cause": {"message": f"missing {missing}"}},
                            })
                            continue
                        if cmd_id in state.seen_command_ids:
                            await ws.send_json({
                                "_tag": "Exit",
                                "requestId": req_id,
                                "exit": {"_tag": "Success", "value": {"sequence": state.seq}},
                            })
                            continue
                        state.seen_command_ids.add(cmd_id)

                        tid = str(payload["threadId"])
                        text = str(payload["text"])
                        dm = payload.get("dispatchMode") or {}
                        dm_type = str(dm.get("type", ""))
                        intent = str(payload.get("deliveryIntent", "auto"))

                        active = state.active_runs.get(tid)
                        if active and (intent in ("steer", "restart") or dm_type in ("steer_active", "restart_active")):
                            state.steer_counts += 1
                            if intent == "restart" or dm_type == "restart_active":
                                active.cancel_event.set()
                                new_run = ActiveRun(f"run-{uuid.uuid4().hex[:8]}", tid, text)
                                state.active_runs[tid] = new_run
                                new_run.task = asyncio.create_task(state.execute_coordinator_run(tid, new_run))
                            else:
                                active.steered_prompt = text
                                active.steer_event.set()
                        else:
                            if active:
                                active.cancel_event.set()
                            new_run = ActiveRun(f"run-{uuid.uuid4().hex[:8]}", tid, text)
                            state.active_runs[tid] = new_run
                            new_run.task = asyncio.create_task(state.execute_coordinator_run(tid, new_run))

                        seq = state.next_seq()
                        await ws.send_json({
                            "_tag": "Exit",
                            "requestId": req_id,
                            "exit": {"_tag": "Success", "value": {"sequence": seq}},
                        })
                        continue

                    if ctype in ("run.interrupt", "thread.stop"):
                        tid = str(payload.get("threadId", ""))
                        state.interrupt_counts += 1
                        active = state.active_runs.get(tid)
                        if active:
                            active.cancel_event.set()
                        seq = state.next_seq()
                        await ws.send_json({
                            "_tag": "Exit",
                            "requestId": req_id,
                            "exit": {"_tag": "Success", "value": {"sequence": seq}},
                        })
                        continue

                    if ctype == "runtime-request.respond":
                        dec = str(payload.get("decision", ""))
                        if dec.lower() in ("acceptalways", "accept_always", "acceptforsession", "accept_for_session"):
                            state.protocol_violations.append(f"forbidden_approval_decision:{dec}")
                            await ws.send_json({
                                "_tag": "Exit",
                                "requestId": req_id,
                                "exit": {"_tag": "Failure", "cause": {"message": "forbidden decision"}},
                            })
                            continue
                        tid = str(payload.get("threadId", ""))
                        rr_id = str(payload.get("requestId", ""))
                        state.runtime_responses.append({"threadId": tid, "requestId": rr_id, "decision": dec})
                        if tid in state.threads:
                            state.threads[tid]["pendingRuntimeRequest"] = None
                            state.threads[tid]["status"] = "running" if dec == "accept" else "interrupted"
                            state.thread_runtime_requests[tid] = [
                                r for r in state.thread_runtime_requests.get(tid, []) if r.get("id") != rr_id
                            ]
                            seq = state.next_seq()
                            await state.enqueue_shell({
                                "kind": "thread.updated",
                                "sequence": seq,
                                "location": "active",
                                "thread": state.shell_thread(tid),
                            })
                            await state.enqueue_thread(tid, {
                                "kind": "event",
                                "sequence": seq,
                                "event": {
                                    "id": f"ev-{seq}",
                                    "threadId": tid,
                                    "runId": "run-appr",
                                    "type": "runtime-request.updated",
                                    "occurredAt": now_iso(),
                                    "payload": {"id": rr_id, "status": "resolved", "decision": dec},
                                },
                            })
                        seq = state.next_seq()
                        await ws.send_json({
                            "_tag": "Exit",
                            "requestId": req_id,
                            "exit": {"_tag": "Success", "value": {"sequence": seq}},
                        })
                        continue

                    if ctype == "thread.model-selection.set":
                        tid = str(payload.get("threadId", ""))
                        if tid in state.threads:
                            state.threads[tid]["modelSelection"] = payload.get("modelSelection")
                        seq = state.next_seq()
                        await ws.send_json({
                            "_tag": "Exit",
                            "requestId": req_id,
                            "exit": {"_tag": "Success", "value": {"sequence": seq}},
                        })
                        continue

                    state.protocol_violations.append(f"unknown_command_type:{ctype}")
                    await ws.send_json({
                        "_tag": "Exit",
                        "requestId": req_id,
                        "exit": {"_tag": "Failure", "cause": {"message": f"unknown {ctype}"}},
                    })
                    continue

                state.protocol_violations.append(f"unknown_rpc_tag:{rpc_tag}")
                await ws.send_json({
                    "_tag": "Exit",
                    "requestId": req_id,
                    "exit": {"_tag": "Failure", "cause": {"message": f"unknown {rpc_tag}"}},
                })
        finally:
            state.all_ws.discard(ws)
            for store in (state.shell_subs, state.thread_subs):
                for key in [k for k in store if k[0] == ws_id]:
                    sub = store.pop(key)
                    sub.closed = True
                    if sub.pump_task:
                        sub.pump_task.cancel()
        return ws

    # --- T3 Code Local Voice Mock Endpoints ---
    async def t3_voice_status(req: web.Request) -> web.Response:
        if not auth_ok(req):
            return web.json_response({"error": "unauthorized"}, status=401)
        return web.json_response({
            "supported": True,
            "modelId": "handy-computer/parakeet-unified-en-0.6b-gguf",
            "supportsStreaming": True,
            "supportsStreamPcm16": True,
            "acceleration": "cpu",
            "modelLoadState": "loaded",
        })

    async def t3_voice_transcribe(req: web.Request) -> web.Response:
        if not auth_ok(req):
            return web.json_response({"error": "unauthorized"}, status=401)
        raw = await req.read()
        if len(raw) < 4:
            return web.json_response({"error": "bad binary framing"}, status=400)
        hdr = struct.unpack("<I", raw[:4])[0]
        json_len = hdr & 0x3FFFFFFF
        opts = json.loads(raw[4:4 + json_len].decode("utf-8"))
        pcm_len = len(raw) - 4 - json_len
        await asyncio.sleep(0.05)
        hint = opts.get("mockText") or f"transcribed {pcm_len} bytes via t3 audio.cpp"
        return web.json_response({"text": hint})

    async def t3_synth_stream(req: web.Request) -> web.Response:
        if not auth_ok(req):
            return web.json_response({"error": "unauthorized"}, status=401)
        body = await req.json()
        text = body.get("text", "")
        dur = max(0.4, min(4.0, len(text) * 0.04))
        wav = make_sine_wav(dur, 24000, 392.0)
        tok = f"syn-{uuid.uuid4().hex[:10]}"
        state.synthesis_tokens[tok] = wav
        await asyncio.sleep(0.04)
        return web.json_response({"token": tok})

    async def t3_synth_audio(req: web.Request) -> web.Response:
        tok = req.query.get("token", "")
        wav = state.synthesis_tokens.pop(tok, None)
        if wav is None:
            return web.json_response({"error": "invalid token"}, status=404)
        return web.Response(body=wav, content_type="audio/wav")

    # --- Cloud Speech Simulator Endpoints (STT + TTS only; zero brain LLM mocks) ---
    async def cloud_deepgram_stt(req: web.Request) -> web.Response:
        body = await req.read()
        sr = int(req.query.get("sample_rate", "16000"))
        pcm_bytes = max(0, len(body) - (44 if body[:4] == b"RIFF" else 0))
        audio_sec = pcm_bytes / (sr * 2)
        state.cloud_usage["deepgram_audio_in_sec"] += audio_sec
        state.cloud_usage["estimated_cost_usd"] += (audio_sec / 60.0) * RATES["deepgram_nova_per_min"]
        await asyncio.sleep(0.06)
        text = req.headers.get("X-Sim-Transcript") or "check the auth thread"
        return web.json_response({
            "simulated_cloud": True,
            "audio_seconds": round(audio_sec, 3),
            "metadata": {"duration": round(audio_sec, 3)},
            "results": {"channels": [{"alternatives": [{"transcript": text, "confidence": 0.97}]}]},
        })

    async def cloud_groq_stt(req: web.Request) -> web.Response:
        reader = await req.multipart()
        audio_bytes = b""
        while True:
            part = await reader.next()
            if part is None:
                break
            if part.name == "file":
                audio_bytes = await part.read()
        pcm_bytes = max(0, len(audio_bytes) - (44 if audio_bytes[:4] == b"RIFF" else 0))
        audio_sec = pcm_bytes / (16000 * 2)
        billed_sec = max(10.0, audio_sec)
        state.cloud_usage["deepgram_audio_in_sec"] += audio_sec
        state.cloud_usage["estimated_cost_usd"] += (billed_sec / 3600.0) * 0.04
        await asyncio.sleep(0.06)
        text = req.headers.get("X-Sim-Transcript") or "check the auth thread"
        return web.json_response({"simulated_cloud": True, "duration": round(audio_sec, 3), "text": text})

    async def cloud_opencode_go_stt(req: web.Request) -> web.Response:
        body = await req.json()
        if not body.get("messages"):
            return web.json_response({"error": "messages required"}, status=400)
        await asyncio.sleep(0.06)
        text = req.headers.get("X-Sim-Transcript") or "check the auth thread"
        return web.json_response({
            "simulated_cloud": True,
            "model": body.get("model", "mimo-v2.6-flash"),
            "choices": [{"index": 0, "message": {"role": "assistant", "content": text}}],
        })

    async def cloud_deepgram_tts(req: web.Request) -> web.Response:
        body = await req.json()
        text = body.get("text", "")
        state.cloud_usage["tts_chars"] += len(text)
        state.cloud_usage["estimated_cost_usd"] += (len(text) / 1_000_000.0) * 30.0
        await asyncio.sleep(0.05)
        wav = make_sine_wav(max(0.5, min(3.5, len(text) * 0.04)), 24000, 350.0)
        return web.Response(body=wav, content_type="audio/wav", headers={"X-Simulated-Cloud": "true"})

    async def cloud_deepgram_tts_ws(req: web.Request) -> web.WebSocketResponse:
        ws = web.WebSocketResponse(heartbeat=20.0)
        await ws.prepare(req)
        sr = int(req.query.get("sample_rate", "48000"))
        async for msg in ws:
            if msg.type != WSMsgType.TEXT:
                continue
            data = json.loads(msg.data)
            if data.get("type") == "Speak":
                text = data.get("text", "")
                state.cloud_usage["tts_chars"] += len(text)
                state.cloud_usage["estimated_cost_usd"] += (len(text) / 1_000_000.0) * 30.0
                pcm = make_sine_pcm16(max(0.4, min(2.5, len(text) * 0.03)), sr, 350.0)
                chunk_size = 4800
                for off in range(0, len(pcm), chunk_size):
                    await ws.send_bytes(pcm[off:off + chunk_size])
                    await asyncio.sleep(0.005)
            elif data.get("type") == "Flush":
                await ws.send_json({"type": "Flushed"})
            elif data.get("type") == "Close":
                break
        await ws.close()
        return ws

    async def cloud_inworld_tts_ws(req: web.Request) -> web.WebSocketResponse:
        ws = web.WebSocketResponse(heartbeat=20.0)
        await ws.prepare(req)
        async for msg in ws:
            if msg.type != WSMsgType.TEXT:
                continue
            data = json.loads(msg.data)
            if data.get("type") == "speak":
                text = data.get("text", "")
                state.cloud_usage["tts_chars"] += len(text)
                state.cloud_usage["estimated_cost_usd"] += (len(text) / 1_000_000.0) * RATES["inworld_tts_per_1m_chars"]
                pcm = make_sine_pcm16(max(0.4, min(2.5, len(text) * 0.03)), 24000, 370.0)
                chunk_size = 4800
                for off in range(0, len(pcm), chunk_size):
                    await ws.send_bytes(pcm[off:off + chunk_size])
                    await asyncio.sleep(0.005)
                await ws.send_json({"type": "flushed", "done": True})
                break
        await ws.close()
        return ws

    async def cloud_openai_tts(req: web.Request) -> web.Response:
        body = await req.json()
        text = body.get("input", "")
        state.cloud_usage["tts_chars"] += len(text)
        state.cloud_usage["estimated_cost_usd"] += (len(text) / 1_000_000.0) * RATES["openai_tts_per_1m_chars"]
        await asyncio.sleep(0.05)
        wav = make_sine_wav(max(0.5, min(3.5, len(text) * 0.04)), 24000, 330.0)
        return web.Response(body=wav, content_type="audio/wav", headers={"X-Simulated-Cloud": "true"})

    async def cloud_openrouter_speech(req: web.Request) -> web.Response:
        body = await req.json()
        text = body.get("input", "")
        fmt = body.get("response_format", "wav")
        state.cloud_usage["tts_chars"] += len(text)
        state.cloud_usage["estimated_cost_usd"] += (len(text) / 1_000_000.0) * RATES["openai_tts_per_1m_chars"]
        await asyncio.sleep(0.05)
        wav = make_sine_wav(max(0.5, min(3.5, len(text) * 0.04)), 24000, 340.0)
        if fmt == "pcm":
            return web.Response(body=wav[44:], content_type="application/octet-stream", headers={"X-Simulated-Cloud": "true"})
        return web.Response(body=wav, content_type="audio/wav", headers={"X-Simulated-Cloud": "true"})

    # --- Control API ---
    async def sim_reset(_: web.Request) -> web.Response:
        state.reset()
        return web.json_response({"ok": True})

    async def sim_config(req: web.Request) -> web.Response:
        body = await req.json()
        state.config.update(body)
        return web.json_response({"ok": True, "config": state.config})

    async def sim_trigger(req: web.Request) -> web.Response:
        body = await req.json()
        ev = str(body.get("event", ""))
        if ev in ("approval", "approval_fresh"):
            state.approval_seq += 1
            rr_id = str(body.get("requestId") or f"req-cmd-{state.approval_seq}")
            tid = str(body.get("threadId") or "thr-deploy")
            cmd_text = str(body.get("command") or "rm -rf dist && pnpm build")
            ts = now_iso()
            pr_min = {"id": rr_id, "kind": "command", "createdAt": ts, "blocking": True}
            state.threads[tid]["pendingRuntimeRequest"] = pr_min
            state.threads[tid]["status"] = "waiting"
            state.thread_runtime_requests[tid] = [pr_min]
            state.thread_turn_items[tid] = [
                {
                    "id": f"ti-appr-{state.approval_seq}",
                    "type": "approval_request",
                    "requestId": rr_id,
                    "requestKind": "command",
                    "prompt": cmd_text,
                    "reason": "Clean build artifacts and verify bundle.",
                    "options": ["accept", "acceptForSession", "acceptAlways", "decline"],
                }
            ]
            seq = state.next_seq()
            await state.enqueue_shell({
                "kind": "thread.updated",
                "sequence": seq,
                "location": "active",
                "thread": state.shell_thread(tid),
            })
            return web.json_response({"ok": True, "requestId": rr_id, "threadId": tid})

        if ev == "question":
            tid = str(body.get("threadId") or "thr-api-auth")
            rr_id = str(body.get("requestId") or "req-q-1")
            ts = now_iso()
            pr_min = {"id": rr_id, "kind": "user_input", "createdAt": ts, "blocking": True}
            state.threads[tid]["pendingRuntimeRequest"] = pr_min
            state.threads[tid]["status"] = "waiting"
            state.thread_runtime_requests[tid] = [pr_min]
            seq = state.next_seq()
            await state.enqueue_shell({
                "kind": "thread.updated",
                "sequence": seq,
                "location": "active",
                "thread": state.shell_thread(tid),
            })
            return web.json_response({"ok": True, "requestId": rr_id, "threadId": tid})

        if ev == "burst_complete":
            async def emit_burst() -> None:
                specs = [
                    ("thr-frontend", "completed", "Frontend tests passed and Safari layout fixed.", None),
                    ("thr-api-auth", "failed", "Rate limit integration test timed out on port 8080.", "Rate limit integration test timed out on port 8080."),
                    ("thr-docs", "completed", "Docs API guide links verified and PR ready.", None),
                ]
                for idx, (tid, status, txt, err) in enumerate(specs):
                    if idx > 0:
                        await asyncio.sleep(0.2)
                    if tid in state.threads:
                        state.threads[tid]["status"] = status
                        state.threads[tid]["lastError"] = err
                        state.threads[tid]["latestVisibleMessage"] = {
                            "id": f"msg-burst-{idx}-{state.seq}",
                            "role": "assistant",
                            "text": txt,
                            "updatedAt": now_iso(),
                        }
                        seq = state.next_seq()
                        await state.enqueue_shell({
                            "kind": "thread.updated",
                            "sequence": seq,
                            "location": "active",
                            "thread": state.shell_thread(tid),
                        })

            asyncio.create_task(emit_burst())
            return web.json_response({"ok": True, "scheduled": 3})

        if ev == "snapshot_required":
            await state.enqueue_shell({"kind": "snapshot-required"})
            return web.json_response({"ok": True})

        return web.json_response({"error": f"unknown event {ev}"}, status=400)

    async def sim_state(_: web.Request) -> web.Response:
        return web.json_response({
            "config": state.config,
            "projects": state.projects,
            "threads": [state.shell_thread(tid) for tid in state.threads],
            "coordinator_threads_created": state.coordinator_threads_created,
            "orphan_coordinator_threads": max(0, len(set(state.coordinator_threads_created)) - 1),
            "launched_threads": state.launched_threads,
            "commands_log": state.commands_log,
            "runtime_responses": state.runtime_responses,
            "hydrated_projections": state.hydrated_projections,
            "ack_counts": state.ack_counts,
            "missing_ack_waits": state.missing_ack_waits,
            "interrupt_counts": state.interrupt_counts,
            "steer_counts": state.steer_counts,
            "protocol_violations": state.protocol_violations,
            "cloud_usage": state.cloud_usage,
        })

    app.add_routes([
        web.post("/api/auth/websocket-ticket/rpc", ws_ticket),
        web.post("/api/auth/websocket-ticket", ws_ticket),
        web.get("/ws", ws_handler),
        web.get("/api/voice/status", t3_voice_status),
        web.post("/api/voice/transcribe", t3_voice_transcribe),
        web.post("/api/voice/synthesis/local/stream", t3_synth_stream),
        web.get("/api/voice/synthesis/audio", t3_synth_audio),
        web.post("/cloud-sim/deepgram-stt", cloud_deepgram_stt),
        web.post("/cloud-sim/deepgram-tts", cloud_deepgram_tts),
        web.get("/cloud-sim/deepgram/v1/speak", cloud_deepgram_tts_ws),
        web.get("/cloud-sim/inworld/tts/ws", cloud_inworld_tts_ws),
        web.post("/cloud-sim/groq/stt", cloud_groq_stt),
        web.post("/cloud-sim/opencode-go/stt", cloud_opencode_go_stt),
        web.post("/cloud-sim/openrouter/audio/transcriptions", cloud_groq_stt),
        web.post("/cloud-sim/openrouter/audio/speech", cloud_openrouter_speech),
        web.post("/cloud-sim/openai-tts", cloud_openai_tts),
        web.post("/sim/reset", sim_reset),
        web.post("/sim/config", sim_config),
        web.post("/sim/trigger", sim_trigger),
        web.get("/sim/state", sim_state),
    ])
    return app


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=18770)
    parser.add_argument("--no-strict-ack", action="store_true")
    args = parser.parse_args()
    web.run_app(
        create_app(strict_ack=not args.no_strict_ack),
        host=args.host,
        port=args.port,
        print=lambda s: print(s, flush=True),
    )


if __name__ == "__main__":
    main()
