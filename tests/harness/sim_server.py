#!/usr/bin/env python3
"""Deterministic multi-agent simulator for the Arena walking voice bakeoff.

Implements:
- T3 Code /ws Effect RPC (Authorization: Bearer test-token or /api/auth/websocket-ticket/rpc)
  - orchestration.subscribeShell
  - orchestration.subscribeThread
  - orchestration.launchThread
  - orchestration.dispatchCommand (message.dispatch, run.interrupt, thread.settle, runtime-request.respond)
- T3 Code local voice mock endpoints (/api/voice/status, /api/voice/transcribe,
  /api/voice/synthesis/local/stream, /api/voice/synthesis/audio, /ws/voice)
- OpenCode-like second backend (/opencode/sessions, /opencode/events)
- Cloud speech/brain simulator (/cloud-sim/groq/chat, /cloud-sim/deepgram-stt,
  /cloud-sim/openai-tts, /cloud-sim/gemini-live) with real schema checks & cost tracking
- Control & assertion API (/sim/reset, /sim/trigger, /sim/state, /sim/t3cli/*)
"""
from __future__ import annotations

import argparse
import asyncio
import base64
import json
import os
import struct
import time
import uuid
import wave
from io import BytesIO
from typing import Any

from aiohttp import WSMsgType, web

AUTH_TOKEN = "test-token"

# Dec 2026 verified rate cards (USD per 1M tokens / per min)
RATES = {
    "gemini_live_audio_in_per_1m": 3.00,
    "gemini_live_audio_out_per_1m": 12.00,
    "gemini_live_text_in_per_1m": 0.75,
    "gemini_live_text_out_per_1m": 4.50,
    "gpt_rt_mini_audio_in_per_1m": 10.00,
    "gpt_rt_mini_audio_out_per_1m": 20.00,
    "gpt_rt_mini_text_in_per_1m": 0.60,
    "gpt_rt_mini_text_out_per_1m": 2.40,
    "deepgram_nova_per_min": 0.0043,
    "openai_tts_per_1m_chars": 15.00,
    "audio_tokens_per_sec": 25.0,  # ~1500 tokens/min standard multimodal estimate
}


def make_sine_wav(duration_s: float = 0.6, sr: int = 16000, freq: float = 440.0) -> bytes:
    import math
    n = int(duration_s * sr)
    samples = bytearray()
    for i in range(n):
        v = int(8000 * math.sin(2.0 * math.pi * freq * i / sr))
        samples.extend(struct.pack("<h", v))
    buf = BytesIO()
    with wave.open(buf, "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sr)
        wf.writeframes(bytes(samples))
    return buf.getvalue()


def initial_projects() -> list[dict[str, Any]]:
    return [
        {"id": "proj-web", "title": "web-app", "workspaceRoot": "/sim/web-app"},
        {"id": "proj-api", "title": "api-server", "workspaceRoot": "/sim/api-server"},
        {"id": "proj-docs", "title": "docs", "workspaceRoot": "/sim/docs"},
    ]


def initial_threads() -> list[dict[str, Any]]:
    now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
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
                "id": "msg-1",
                "role": "assistant",
                "text": "Token refresh retry loop fixed and all 24 auth unit tests passed.",
                "updatedAt": now,
            },
            "lineage": {"relationshipToParent": None},
            "latestRunQuiet": False,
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
                "id": "msg-2",
                "role": "assistant",
                "text": "Updating JWT expiry validation middleware.",
                "updatedAt": now,
            },
            "lineage": {"relationshipToParent": None},
            "latestRunQuiet": False,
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
                "id": "msg-3",
                "role": "assistant",
                "text": "Waiting for next frontend instruction.",
                "updatedAt": now,
            },
            "lineage": {"relationshipToParent": None},
            "latestRunQuiet": False,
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
                "id": "msg-4",
                "role": "assistant",
                "text": "Preparing production web-app build.",
                "updatedAt": now,
            },
            "lineage": {"relationshipToParent": None},
            "latestRunQuiet": False,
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
                "id": "msg-5",
                "role": "assistant",
                "text": "Checking broken links in API reference.",
                "updatedAt": now,
            },
            "lineage": {"relationshipToParent": None},
            "latestRunQuiet": False,
        },
    ]


class SimState:
    def __init__(self) -> None:
        self.reset()
        self.ws_clients: set[tuple[web.WebSocketResponse, str | None]] = set()
        self.synthesis_tokens: dict[str, bytes] = {}
        self.ws_tickets: set[str] = set()

    def reset(self) -> None:
        self.seq = 1
        self.projects = initial_projects()
        self.threads = {t["id"]: t for t in initial_threads()}
        self.commands_log: list[dict[str, Any]] = []
        self.launched_threads: list[dict[str, Any]] = []
        self.runtime_responses: list[dict[str, Any]] = []
        self.pending_details: dict[str, dict[str, Any]] = {}
        self.opencode_sessions = [
            {"id": "oc-1", "project": "web-app", "title": "CSS cleanup", "status": "idle"},
        ]
        self.cloud_usage = {
            "groq_requests": 0,
            "groq_prompt_tokens": 0,
            "groq_completion_tokens": 0,
            "gemini_ws_sessions": 0,
            "gemini_audio_in_sec": 0.0,
            "gemini_audio_out_sec": 0.0,
            "gemini_text_in_tokens": 0,
            "gemini_text_out_tokens": 0,
            "deepgram_audio_in_sec": 0.0,
            "openai_tts_chars": 0,
            "estimated_cost_usd": 0.0,
        }

    def snapshot(self) -> dict[str, Any]:
        return {
            "projects": self.projects,
            "threads": list(self.threads.values()),
            "snapshotSequence": self.seq,
        }

    async def broadcast_shell(self, event: dict[str, Any]) -> None:
        self.seq += 1
        event = {**event, "sequence": self.seq}
        dead = []
        for ws, req_id in list(self.ws_clients):
            if ws.closed:
                dead.append((ws, req_id))
                continue
            if req_id is None:
                continue
            try:
                await ws.send_json({"_tag": "Chunk", "requestId": req_id, "values": [event]})
            except Exception:
                dead.append((ws, req_id))
        for item in dead:
            self.ws_clients.discard(item)


STATE = SimState()


def is_authed(request: web.Request) -> bool:
    auth = request.headers.get("Authorization", "")
    if auth == f"Bearer {AUTH_TOKEN}":
        return True
    ticket = request.query.get("wsTicket")
    if ticket and ticket in STATE.ws_tickets:
        return True
    return False


async def handle_ws_ticket(request: web.Request) -> web.Response:
    if request.headers.get("Authorization", "") != f"Bearer {AUTH_TOKEN}":
        return web.json_response({"error": "unauthorized"}, status=401)
    ticket = f"tkt-{uuid.uuid4().hex[:12]}"
    STATE.ws_tickets.add(ticket)
    return web.json_response({"ticket": ticket, "expiresAt": time.time() + 300})


async def handle_ws(request: web.Request) -> web.WebSocketResponse:
    if not is_authed(request):
        raise web.HTTPUnauthorized(text="unauthorized")
    ws = web.WebSocketResponse(heartbeat=20.0)
    await ws.prepare(request)
    sub_entry: tuple[web.WebSocketResponse, str | None] | None = None
    try:
        async for msg in ws:
            if msg.type != WSMsgType.TEXT:
                continue
            try:
                data = json.loads(msg.data)
            except json.JSONDecodeError:
                continue
            tag_type = data.get("_tag")
            if tag_type == "Ping":
                await ws.send_json({"_tag": "Pong"})
                continue
            if tag_type != "Request":
                continue
            req_id = str(data.get("id", "0"))
            rpc_tag = data.get("tag", "")
            payload = data.get("payload") or {}

            if rpc_tag == "orchestration.subscribeShell":
                sub_entry = (ws, req_id)
                STATE.ws_clients.add(sub_entry)
                await ws.send_json(
                    {
                        "_tag": "Chunk",
                        "requestId": req_id,
                        "values": [
                            {"type": "snapshot", **STATE.snapshot()},
                            {"type": "synchronized", "sequence": STATE.seq},
                        ],
                    }
                )
            elif rpc_tag == "orchestration.subscribeThread":
                tid = payload.get("threadId")
                thr = STATE.threads.get(tid)
                detail = STATE.pending_details.get(tid)
                items = []
                if detail:
                    items.append(detail)
                await ws.send_json(
                    {
                        "_tag": "Chunk",
                        "requestId": req_id,
                        "values": [
                            {"type": "thread.snapshot", "thread": thr, "pendingDetails": items}
                        ],
                    }
                )
            elif rpc_tag == "orchestration.launchThread":
                STATE.commands_log.append({"rpc": rpc_tag, "payload": payload, "ts": time.time()})
                proj_id = payload.get("projectId") or "proj-api"
                ws_strat = payload.get("workspaceStrategy") or {}
                new_id = f"thr-new-{uuid.uuid4().hex[:6]}"
                thr = {
                    "id": new_id,
                    "projectId": proj_id,
                    "title": payload.get("title") or "New Task",
                    "branch": ws_strat.get("branch") or f"feat/{new_id}",
                    "status": "running",
                    "lastError": None,
                    "pendingRuntimeRequest": None,
                    "latestVisibleMessage": {
                        "id": f"msg-{uuid.uuid4().hex[:6]}",
                        "role": "assistant",
                        "text": f"Started work on {payload.get('message', '')[:120]}",
                        "updatedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                    },
                    "lineage": {"relationshipToParent": None},
                    "latestRunQuiet": False,
                    "workspaceStrategy": ws_strat,
                }
                STATE.threads[new_id] = thr
                STATE.launched_threads.append({**payload, "threadId": new_id})
                await ws.send_json({"_tag": "Exit", "requestId": req_id, "value": {"_tag": "Success", "value": {"threadId": new_id, "thread": thr}}})
                await STATE.broadcast_shell({"type": "thread.updated", "thread": thr})
            elif rpc_tag == "orchestration.dispatchCommand":
                STATE.commands_log.append({"rpc": rpc_tag, "payload": payload, "ts": time.time()})
                cmd_type = payload.get("type") or payload.get("command")
                tid = payload.get("threadId")
                if cmd_type == "runtime-request.respond":
                    STATE.runtime_responses.append({**payload, "ts": time.time()})
                    req_target = payload.get("requestId")
                    thr = STATE.threads.get(tid)
                    if thr and thr.get("pendingRuntimeRequest") and thr["pendingRuntimeRequest"].get("id") == req_target:
                        thr["pendingRuntimeRequest"] = None
                        thr["status"] = "running" if payload.get("decision") == "accept" else "interrupted"
                        STATE.pending_details.pop(tid, None)
                        await STATE.broadcast_shell({"type": "thread.updated", "thread": thr})
                    await ws.send_json({"_tag": "Exit", "requestId": req_id, "value": {"_tag": "Success", "value": {"ok": True}}})
                elif cmd_type == "message.dispatch":
                    thr = STATE.threads.get(tid)
                    if thr:
                        thr["status"] = "running"
                        thr["latestVisibleMessage"] = {
                            "id": f"msg-{uuid.uuid4().hex[:6]}",
                            "role": "user",
                            "text": payload.get("message") or payload.get("text") or "",
                            "updatedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                        }
                        await STATE.broadcast_shell({"type": "thread.updated", "thread": thr})
                    await ws.send_json({"_tag": "Exit", "requestId": req_id, "value": {"_tag": "Success", "value": {"ok": True}}})
                else:
                    await ws.send_json({"_tag": "Exit", "requestId": req_id, "value": {"_tag": "Success", "value": {"ok": True}}})
            else:
                await ws.send_json({"_tag": "Exit", "requestId": req_id, "value": {"_tag": "Success", "value": {"ok": True}}})
    finally:
        if sub_entry:
            STATE.ws_clients.discard(sub_entry)
    return ws


# --- Control API ---
async def handle_reset(request: web.Request) -> web.Response:
    STATE.reset()
    await STATE.broadcast_shell({"type": "snapshot", **STATE.snapshot()})
    return web.json_response({"ok": True})


async def handle_state(request: web.Request) -> web.Response:
    return web.json_response(
        {
            "projects": STATE.projects,
            "threads": list(STATE.threads.values()),
            "launched_threads": STATE.launched_threads,
            "commands_log": STATE.commands_log,
            "runtime_responses": STATE.runtime_responses,
            "cloud_usage": STATE.cloud_usage,
        }
    )


async def handle_trigger(request: web.Request) -> web.Response:
    body = await request.json()
    ev = body.get("event")
    if ev == "approval":
        tid = body.get("threadId", "thr-deploy")
        rid = body.get("requestId", "req-appr-1")
        cmd = body.get("command", "rm -rf dist && pnpm build")
        thr = STATE.threads[tid]
        thr["status"] = "waiting"
        thr["pendingRuntimeRequest"] = {
            "id": rid,
            "kind": "command",
            "createdAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "blocking": True,
            "detail": cmd,
        }
        STATE.pending_details[tid] = {"kind": "approval_request", "requestId": rid, "command": cmd, "reason": "Clean build output"}
        await STATE.broadcast_shell({"type": "thread.updated", "thread": thr})
        return web.json_response({"ok": True, "requestId": rid})
    if ev == "question":
        tid = body.get("threadId", "thr-api-auth")
        rid = body.get("requestId", "req-q-1")
        prompt = body.get("prompt", "Use Postgres or SQLite for the cache?")
        opts = body.get("options", ["Postgres", "SQLite"])
        thr = STATE.threads[tid]
        thr["status"] = "waiting"
        thr["pendingRuntimeRequest"] = {
            "id": rid,
            "kind": "user_input",
            "createdAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "blocking": True,
            "prompt": prompt,
            "options": opts,
        }
        STATE.pending_details[tid] = {"kind": "user_input_request", "requestId": rid, "prompt": prompt, "options": opts}
        await STATE.broadcast_shell({"type": "thread.updated", "thread": thr})
        return web.json_response({"ok": True, "requestId": rid})
    if ev == "burst_complete":
        async def emit_burst() -> None:
            specs = [
                ("thr-frontend", "Frontend tests passed and Safari layout fixed."),
                ("thr-api-auth", "API auth middleware completed with 18 passing checks."),
                ("thr-docs", "Docs API guide links verified and PR ready."),
            ]
            for i, (tid, txt) in enumerate(specs):
                if i > 0:
                    await asyncio.sleep(0.4)
                thr = STATE.threads[tid]
                thr["status"] = "completed"
                thr["latestVisibleMessage"] = {
                    "id": f"msg-burst-{i}",
                    "role": "assistant",
                    "text": txt,
                    "updatedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                }
                await STATE.broadcast_shell({"type": "thread.updated", "thread": thr})
            # Also mark a simulated API failure message ready for S5 barge-in query
            STATE.threads["thr-api-auth"]["lastError"] = "Rate limit integration test timed out on port 8080."
        asyncio.create_task(emit_burst())
        return web.json_response({"ok": True, "scheduled": 3})
    return web.json_response({"error": f"unknown event {ev}"}, status=400)


# --- T3 CLI Shim REST helpers ---
async def handle_t3cli_list(request: web.Request) -> web.Response:
    return web.json_response({"projects": STATE.projects, "threads": list(STATE.threads.values())})


async def handle_t3cli_start(request: web.Request) -> web.Response:
    body = await request.json()
    proj = body.get("project", "proj-api")
    if not proj.startswith("proj-"):
        for p in STATE.projects:
            if p["title"] == proj:
                proj = p["id"]
                break
    new_id = f"thr-new-{uuid.uuid4().hex[:6]}"
    ws_strat = {"type": "worktree", "branch": body.get("branch")} if body.get("worktree") else {"type": "root"}
    thr = {
        "id": new_id,
        "projectId": proj,
        "title": body.get("title") or "New Task",
        "branch": body.get("branch") or f"feat/{new_id}",
        "status": "running",
        "lastError": None,
        "pendingRuntimeRequest": None,
        "latestVisibleMessage": {"id": "msg-cli", "role": "assistant", "text": "Started via CLI.", "updatedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())},
        "lineage": {"relationshipToParent": None},
        "latestRunQuiet": False,
        "workspaceStrategy": ws_strat,
    }
    STATE.threads[new_id] = thr
    STATE.launched_threads.append({"projectId": proj, "message": body.get("message", ""), "workspaceStrategy": ws_strat, "threadId": new_id, "via": "t3-cli"})
    await STATE.broadcast_shell({"type": "thread.updated", "thread": thr})
    return web.json_response({"threadId": new_id, "thread": thr})


async def handle_t3cli_send(request: web.Request) -> web.Response:
    body = await request.json()
    tid = body.get("threadId")
    msg = body.get("message", "")
    STATE.commands_log.append({"rpc": "cli.thread.send", "payload": body, "ts": time.time()})
    thr = STATE.threads.get(tid)
    if not thr:
        return web.json_response({"error": "not found"}, status=404)
    if thr.get("pendingRuntimeRequest"):
        rid = thr["pendingRuntimeRequest"]["id"]
        STATE.runtime_responses.append({"threadId": tid, "requestId": rid, "decision": "accept" if "approve" in msg.lower() else "decline", "via": "t3-cli"})
    return web.json_response({"ok": True, "reply": f"Dispatched to {thr['title']}."})


# --- T3 Code Local Voice Mock Endpoints (for Candidate 3 --speech-backend t3 contract test) ---
async def handle_t3_voice_status(request: web.Request) -> web.Response:
    if not is_authed(request):
        return web.json_response({"error": "unauthorized"}, status=401)
    return web.json_response({
        "supported": True,
        "modelId": "handy-computer/parakeet-unified-en-0.6b-gguf",
        "supportsStreaming": True,
        "supportsStreamPcm16": True,
        "acceleration": "cpu",
        "modelLoadState": "loaded",
    })


async def handle_t3_voice_transcribe(request: web.Request) -> web.Response:
    if not is_authed(request):
        return web.json_response({"error": "unauthorized"}, status=401)
    raw = await request.read()
    if len(raw) < 4:
        return web.json_response({"error": "bad binary framing"}, status=400)
    hdr = struct.unpack("<I", raw[:4])[0]
    json_len = hdr & 0x3FFFFFFF
    opts = json.loads(raw[4:4 + json_len].decode("utf-8"))
    pcm_len = len(raw) - 4 - json_len
    await asyncio.sleep(0.08)
    hint = opts.get("mockText") or f"transcribed {pcm_len} bytes via t3 audio.cpp"
    return web.json_response({"text": hint})


async def handle_t3_synth_stream(request: web.Request) -> web.Response:
    if not is_authed(request):
        return web.json_response({"error": "unauthorized"}, status=401)
    body = await request.json()
    text = body.get("text", "")
    dur = max(0.4, min(4.0, len(text) * 0.04))
    wav = make_sine_wav(dur, 24000, 392.0)
    tok = f"syn-{uuid.uuid4().hex[:10]}"
    STATE.synthesis_tokens[tok] = wav
    await asyncio.sleep(0.06)
    return web.json_response({"token": tok})


async def handle_t3_synth_audio(request: web.Request) -> web.Response:
    tok = request.query.get("token", "")
    wav = STATE.synthesis_tokens.pop(tok, None)
    if wav is None:
        return web.json_response({"error": "invalid token"}, status=404)
    return web.Response(body=wav, content_type="audio/wav")


# --- OpenCode Second AgentBackend Mock ---
async def handle_opencode_sessions(request: web.Request) -> web.Response:
    if request.method == "POST":
        body = await request.json()
        s = {"id": f"oc-{uuid.uuid4().hex[:6]}", "project": body.get("project", "web-app"), "title": body.get("title", "OpenCode task"), "status": "running"}
        STATE.opencode_sessions.append(s)
        return web.json_response(s, status=201)
    return web.json_response({"sessions": STATE.opencode_sessions})


# --- Simulated Cloud Voice & Brain Endpoints (EXPLICITLY TAGGED simulated_cloud) ---
def _route_tool_calls(user_text: str) -> tuple[str, list[dict[str, Any]]]:
    low = user_text.lower()
    calls: list[dict[str, Any]] = []
    if "rate limit" in low or ("start" in low and "api" in low):
        calls.append({"name": "get_thread_status", "arguments": {"query": "auth fix"}})
        calls.append({"name": "launch_thread", "arguments": {"project": "api-server", "title": "Fix rate limiter", "message": "Fix the rate limiter in api-server", "worktree": True}})
        reply = "Auth refresh in web-app passed all twenty four tests. I started a new worktree thread in api-server to fix the rate limiter."
    elif "frontend" in low or "safari" in low or "button" in low:
        calls.append({"name": "send_message", "arguments": {"threadId": "thr-frontend", "message": user_text, "mode": "queue"}})
        reply = "Sent that to Frontend UI in web-app to rerun the button tests and check mobile Safari."
    elif "approve once" in low or "allow once" in low:
        calls.append({"name": "respond_approval", "arguments": {"decision": "accept"}})
        reply = "Approved once for the pending Deploy Script command."
    elif "yeah" in low or "okay" in low or "uh-huh" in low or "uh huh" in low:
        reply = "Please say approve once or decline explicitly for the pending Deploy Script command."
    elif "api failure" in low or "hold on" in low or "stop talking" in low:
        calls.append({"name": "get_thread_status", "arguments": {"query": "api-server"}})
        reply = "The API auth middleware hit a rate limit test timeout on port 8080."
    elif "list thread" in low or "what thread" in low or "have access to" in low:
        calls.append({"name": "list_threads", "arguments": {}})
        reply = ""
    elif "auth" in low:
        reply = "Do you mean Auth Refresh in web-app, or Auth Middleware in api-server?"
    else:
        reply = "Got it. I checked your active threads and nothing else needs attention right now."
    return reply, calls


async def handle_cloud_groq_chat(request: web.Request) -> web.Response:
    """OpenAI/Groq chat completions simulator with schema check & realistic ~260ms latency."""
    body = await request.json()
    messages = body.get("messages")
    if not isinstance(messages, list) or not messages:
        return web.json_response({"error": "messages array required"}, status=400)
    last_user = ""
    for m in reversed(messages):
        if m.get("role") == "user":
            last_user = str(m.get("content", ""))
            break
    if "User said:" in last_user:
        last_user = last_user.split("User said:", 1)[1].strip()
    elif "\nUser:" in last_user:
        last_user = last_user.split("\nUser:", 1)[1].strip()
    await asyncio.sleep(0.26)  # realistic Groq TTFB + short generation
    reply, calls = _route_tool_calls(last_user)
    prompt_chars = sum(len(json.dumps(m)) for m in messages) + len(json.dumps(body.get("tools", [])))
    p_toks = max(120, prompt_chars // 4)
    c_toks = max(20, len(reply) // 4 + len(calls) * 24)
    STATE.cloud_usage["groq_requests"] += 1
    STATE.cloud_usage["groq_prompt_tokens"] += p_toks
    STATE.cloud_usage["groq_completion_tokens"] += c_toks
    tool_calls_out = [
        {"id": f"call_{i}", "type": "function", "function": {"name": c["name"], "arguments": json.dumps(c["arguments"])}}
        for i, c in enumerate(calls)
    ]
    return web.json_response({
        "id": f"chatcmpl-sim-{uuid.uuid4().hex[:8]}",
        "model": body.get("model", "openai/gpt-oss-20b"),
        "simulated_cloud": True,
        "choices": [{
            "index": 0,
            "finish_reason": "tool_calls" if tool_calls_out else "stop",
            "message": {"role": "assistant", "content": reply, "tool_calls": tool_calls_out},
        }],
        "usage": {"prompt_tokens": p_toks, "completion_tokens": c_toks, "total_tokens": p_toks + c_toks},
    })


async def handle_cloud_deepgram_stt(request: web.Request) -> web.Response:
    """Deepgram-style STT simulator (counts real audio seconds uploaded)."""
    body = await request.read()
    sr = int(request.query.get("sample_rate", "16000"))
    # Assume PCM16 if raw, else subtract WAV header
    pcm_bytes = max(0, len(body) - (44 if body[:4] == b"RIFF" else 0))
    audio_sec = pcm_bytes / (sr * 2)
    STATE.cloud_usage["deepgram_audio_in_sec"] += audio_sec
    STATE.cloud_usage["estimated_cost_usd"] += (audio_sec / 60.0) * RATES["deepgram_nova_per_min"]
    await asyncio.sleep(0.22)
    text = request.headers.get("X-Sim-Transcript") or "check the auth thread"
    return web.json_response({
        "simulated_cloud": True,
        "audio_seconds": round(audio_sec, 3),
        "metadata": {"duration": round(audio_sec, 3)},
        "results": {"channels": [{"alternatives": [{"transcript": text, "confidence": 0.97}]}]},
    })


async def handle_cloud_groq_stt(request: web.Request) -> web.Response:
    """Groq Whisper multipart STT simulator."""
    reader = await request.multipart()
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
    STATE.cloud_usage["deepgram_audio_in_sec"] += audio_sec
    STATE.cloud_usage["estimated_cost_usd"] += (billed_sec / 3600.0) * 0.04
    await asyncio.sleep(0.18)
    text = request.headers.get("X-Sim-Transcript") or "check the auth thread"
    return web.json_response({
        "simulated_cloud": True,
        "duration": round(audio_sec, 3),
        "text": text,
    })


async def handle_cloud_opencode_go_stt(request: web.Request) -> web.Response:
    """OpenCode Go mimo-v2.6-flash multimodal audio STT simulator."""
    body = await request.json()
    msgs = body.get("messages") or []
    if not msgs:
        return web.json_response({"error": "messages required"}, status=400)
    await asyncio.sleep(0.20)
    text = request.headers.get("X-Sim-Transcript") or "check the auth thread"
    return web.json_response({
        "simulated_cloud": True,
        "model": body.get("model", "mimo-v2.6-flash"),
        "choices": [{"index": 0, "message": {"role": "assistant", "content": text}}],
    })


async def handle_cloud_opencode_go_chat(request: web.Request) -> web.Response:
    """OpenCode Go chat completions simulator returning content=None on tool calls (matches real API)."""
    body = await request.json()
    messages = body.get("messages")
    if not isinstance(messages, list) or not messages:
        return web.json_response({"error": "messages array required"}, status=400)
    last_user = ""
    for m in reversed(messages):
        if m.get("role") == "user":
            last_user = str(m.get("content", ""))
            break
    if "User said:" in last_user:
        last_user = last_user.split("User said:", 1)[1].strip()
    elif "\nUser:" in last_user:
        last_user = last_user.split("\nUser:", 1)[1].strip()
    await asyncio.sleep(0.22)
    reply, calls = _route_tool_calls(last_user)
    STATE.cloud_usage["groq_requests"] += 1
    tool_calls_out = [
        {"id": f"call_{i}", "type": "function", "function": {"name": c["name"], "arguments": json.dumps(c["arguments"])}}
        for i, c in enumerate(calls)
    ]
    return web.json_response({
        "id": f"chatcmpl-go-sim-{uuid.uuid4().hex[:8]}",
        "model": body.get("model", "glm-5.3-flash"),
        "simulated_cloud": True,
        "choices": [{
            "index": 0,
            "finish_reason": "tool_calls" if tool_calls_out else "stop",
            "message": {"role": "assistant", "content": None if tool_calls_out else reply, "tool_calls": tool_calls_out},
        }],
        "usage": {"prompt_tokens": 220, "completion_tokens": 35, "total_tokens": 255},
    })


async def handle_cloud_deepgram_tts(request: web.Request) -> web.Response:
    body = await request.json()
    text = body.get("text", "")
    STATE.cloud_usage["openai_tts_chars"] += len(text)
    STATE.cloud_usage["estimated_cost_usd"] += (len(text) / 1_000_000.0) * 30.0
    await asyncio.sleep(0.20)
    wav = make_sine_wav(max(0.5, min(3.5, len(text) * 0.045)), 24000, 350.0)
    return web.Response(body=wav, content_type="audio/wav", headers={"X-Simulated-Cloud": "true"})


async def handle_cloud_openai_tts(request: web.Request) -> web.Response:
    body = await request.json()
    text = body.get("input", "")
    STATE.cloud_usage["openai_tts_chars"] += len(text)
    STATE.cloud_usage["estimated_cost_usd"] += (len(text) / 1_000_000.0) * RATES["openai_tts_per_1m_chars"]
    await asyncio.sleep(0.24)
    wav = make_sine_wav(max(0.5, min(3.5, len(text) * 0.045)), 16000, 330.0)
    return web.Response(body=wav, content_type="audio/wav", headers={"X-Simulated-Cloud": "true"})


async def handle_cloud_openrouter_chat(request: web.Request) -> web.Response:
    """OpenRouter chat completions simulator with usage.cost tracking."""
    body = await request.json()
    messages = body.get("messages")
    if not isinstance(messages, list) or not messages:
        return web.json_response({"error": "messages array required"}, status=400)
    last_user = ""
    for m in reversed(messages):
        if m.get("role") == "user":
            last_user = str(m.get("content", ""))
            break
    if "User said:" in last_user:
        last_user = last_user.split("User said:", 1)[1].strip()
    elif "\nUser:" in last_user:
        last_user = last_user.split("\nUser:", 1)[1].strip()
    await asyncio.sleep(0.20)
    reply, calls = _route_tool_calls(last_user)
    prompt_chars = sum(len(json.dumps(m)) for m in messages) + len(json.dumps(body.get("tools", [])))
    p_toks = max(120, prompt_chars // 4)
    c_toks = max(20, len(reply) // 4 + len(calls) * 24)
    cost = (p_toks / 1_000_000.0) * 0.06 + (c_toks / 1_000_000.0) * 0.16
    STATE.cloud_usage["groq_requests"] += 1
    STATE.cloud_usage["groq_prompt_tokens"] += p_toks
    STATE.cloud_usage["groq_completion_tokens"] += c_toks
    STATE.cloud_usage["estimated_cost_usd"] += cost
    tool_calls_out = [
        {"id": f"call_{i}", "type": "function", "function": {"name": c["name"], "arguments": json.dumps(c["arguments"])}}
        for i, c in enumerate(calls)
    ]
    return web.json_response({
        "id": f"chatcmpl-or-sim-{uuid.uuid4().hex[:8]}",
        "model": body.get("model", "deepseek/deepseek-v4.1-flash-1214"),
        "simulated_cloud": True,
        "choices": [{
            "index": 0,
            "finish_reason": "tool_calls" if tool_calls_out else "stop",
            "message": {"role": "assistant", "content": reply, "tool_calls": tool_calls_out},
        }],
        "usage": {
            "prompt_tokens": p_toks,
            "completion_tokens": c_toks,
            "total_tokens": p_toks + c_toks,
            "cost": round(cost, 8),
        },
    })


async def handle_cloud_openrouter_speech(request: web.Request) -> web.Response:
    """OpenRouter /audio/speech simulator (returns 24 kHz WAV or raw PCM16 when response_format=='pcm')."""
    body = await request.json()
    text = body.get("input", "")
    fmt = body.get("response_format", "wav")
    STATE.cloud_usage["openai_tts_chars"] += len(text)
    STATE.cloud_usage["estimated_cost_usd"] += (len(text) / 1_000_000.0) * RATES["openai_tts_per_1m_chars"]
    await asyncio.sleep(0.18)
    wav = make_sine_wav(max(0.5, min(3.5, len(text) * 0.045)), 24000, 340.0)
    if fmt == "pcm":
        return web.Response(body=wav[44:], content_type="application/octet-stream", headers={"X-Simulated-Cloud": "true"})
    return web.Response(body=wav, content_type="audio/wav", headers={"X-Simulated-Cloud": "true"})


async def handle_cloud_gemini_live_ws(request: web.WebSocketResponse) -> web.WebSocketResponse:
    """Gemini Live BidiGenerateContent WS simulator supporting both v1beta audio+activityEnd and text."""
    ws = web.WebSocketResponse(heartbeat=20.0)
    await ws.prepare(request)
    STATE.cloud_usage["gemini_ws_sessions"] += 1
    pcm_in_bytes = 0
    try:
        async for msg in ws:
            if msg.type != WSMsgType.TEXT:
                continue
            data = json.loads(msg.data)
            if "setup" in data:
                await ws.send_json({"setupComplete": {}, "simulated_cloud": True})
                continue
            if "toolResponse" in data:
                await ws.send_json({"serverContent": {"turnComplete": True}})
                continue
            if "realtimeInput" in data:
                ri = data["realtimeInput"]
                if "audio" in ri:
                    pcm_in_bytes += len(base64.b64decode(ri["audio"].get("data", "")))
                for ch in ri.get("mediaChunks", []):
                    pcm_in_bytes += len(base64.b64decode(ch.get("data", "")))
                if "activityEnd" in ri or ri.get("audioStreamEnd"):
                    in_sec = pcm_in_bytes / (16000 * 2)
                    pcm_in_bytes = 0
                    await asyncio.sleep(0.30)
                    user_text = ri.get("simTranscript") or request.headers.get("X-Sim-Transcript") or ""
                    reply, calls = _route_tool_calls(user_text)
                    out_sec = max(1.0, len(reply) * 0.055)
                    STATE.cloud_usage["gemini_audio_in_sec"] += in_sec
                    STATE.cloud_usage["gemini_audio_out_sec"] += out_sec
                    wav = make_sine_wav(min(3.5, out_sec), 24000, 440.0)
                    payload: dict[str, Any] = {
                        "simulated_cloud": True,
                        "serverContent": {
                            "modelTurn": {
                                "parts": [
                                    {"text": reply},
                                    {"inlineData": {"mimeType": "audio/wav", "data": base64.b64encode(wav).decode("ascii")}},
                                ]
                            },
                            "turnComplete": not bool(calls),
                        },
                    }
                    if calls:
                        payload["toolCall"] = {"functionCalls": [{"id": f"fc_{i}", "name": c["name"], "args": c["arguments"]} for i, c in enumerate(calls)]}
                    await ws.send_json(payload)
                continue
            if "clientContent" in data:
                turns = data["clientContent"].get("turns", [])
                user_text = ""
                for t in turns:
                    for p in t.get("parts", []):
                        if "text" in p:
                            user_text += p["text"]
                in_sec = pcm_in_bytes / (16000 * 2)
                pcm_in_bytes = 0
                await asyncio.sleep(0.35)  # realistic Gemini Live TTFB
                reply, calls = _route_tool_calls(user_text)
                out_sec = max(1.0, len(reply) * 0.055)
                in_toks = in_sec * RATES["audio_tokens_per_sec"]
                out_toks = out_sec * RATES["audio_tokens_per_sec"]
                STATE.cloud_usage["gemini_audio_in_sec"] += in_sec
                STATE.cloud_usage["gemini_audio_out_sec"] += out_sec
                STATE.cloud_usage["gemini_text_in_tokens"] += max(100, len(user_text) // 4)
                STATE.cloud_usage["gemini_text_out_tokens"] += max(15, len(reply) // 4)
                STATE.cloud_usage["estimated_cost_usd"] += (
                    (in_toks / 1_000_000.0) * RATES["gemini_live_audio_in_per_1m"]
                    + (out_toks / 1_000_000.0) * RATES["gemini_live_audio_out_per_1m"]
                )
                wav = make_sine_wav(min(3.5, out_sec), 24000, 440.0)
                await ws.send_json({
                    "simulated_cloud": True,
                    "toolCall": {"functionCalls": [{"id": f"fc_{i}", "name": c["name"], "args": c["arguments"]} for i, c in enumerate(calls)]} if calls else None,
                    "serverContent": {
                        "modelTurn": {
                            "parts": [
                                {"text": reply},
                                {"inlineData": {"mimeType": "audio/wav", "data": base64.b64encode(wav).decode("ascii")}},
                            ]
                        },
                        "turnComplete": True,
                    },
                })
    finally:
        pass
    return ws


def create_app() -> web.Application:
    app = web.Application(client_max_size=16 * 1024 * 1024)
    app.router.add_post("/api/auth/websocket-ticket/rpc", handle_ws_ticket)
    app.router.add_post("/api/auth/websocket-ticket", handle_ws_ticket)
    app.router.add_get("/ws", handle_ws)
    app.router.add_post("/sim/reset", handle_reset)
    app.router.add_get("/sim/state", handle_state)
    app.router.add_post("/sim/trigger", handle_trigger)
    app.router.add_get("/sim/t3cli/threads", handle_t3cli_list)
    app.router.add_post("/sim/t3cli/start", handle_t3cli_start)
    app.router.add_post("/sim/t3cli/send", handle_t3cli_send)
    app.router.add_get("/api/voice/status", handle_t3_voice_status)
    app.router.add_post("/api/voice/transcribe", handle_t3_voice_transcribe)
    app.router.add_post("/api/voice/synthesis/local/stream", handle_t3_synth_stream)
    app.router.add_get("/api/voice/synthesis/audio", handle_t3_synth_audio)
    app.router.add_get("/opencode/sessions", handle_opencode_sessions)
    app.router.add_post("/opencode/sessions", handle_opencode_sessions)
    app.router.add_post("/cloud-sim/groq/chat", handle_cloud_groq_chat)
    app.router.add_post("/cloud-sim/groq/stt", handle_cloud_groq_stt)
    app.router.add_post("/cloud-sim/opencode-go/stt", handle_cloud_opencode_go_stt)
    app.router.add_post("/cloud-sim/opencode-go/chat", handle_cloud_opencode_go_chat)
    app.router.add_post("/cloud-sim/deepgram-stt", handle_cloud_deepgram_stt)
    app.router.add_post("/cloud-sim/deepgram-tts", handle_cloud_deepgram_tts)
    app.router.add_post("/cloud-sim/openai-tts", handle_cloud_openai_tts)
    app.router.add_post("/cloud-sim/openrouter/chat/completions", handle_cloud_openrouter_chat)
    app.router.add_post("/cloud-sim/openrouter/audio/transcriptions", handle_cloud_groq_stt)
    app.router.add_post("/cloud-sim/openrouter/audio/speech", handle_cloud_openrouter_speech)
    app.router.add_get("/cloud-sim/gemini-live", handle_cloud_gemini_live_ws)
    return app


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=18770)
    args = parser.parse_args()
    web.run_app(create_app(), host=args.host, port=args.port, print=lambda s: print(s, flush=True))


if __name__ == "__main__":
    main()
