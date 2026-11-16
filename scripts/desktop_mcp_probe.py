"""Probe the bundled desktop App Tools MCP without an App Server client.

The desktop must provide its pipe and real executor thread metadata. No pipe
discovery, credential extraction, or fabricated caller identity is performed.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import queue
import random
import sqlite3
import struct
import subprocess
import sys
import threading
import time
import uuid
import zlib


PROJECT_ROOT = Path(__file__).resolve().parents[1]
READ_TOOLS = {"list_projects", "list_threads", "read_thread", "wait_threads"}


class McpClient:
    def __init__(self, server: Path, minimal_env=False):
        node = Path(os.environ.get("CODEX_MCP_NODE_PATH", ""))
        if not node.is_file():
            raise RuntimeError("The desktop did not provide a Node runtime")
        if not os.environ.get("CODEX_APP_TOOLS_PIPE_PATH"):
            raise RuntimeError("The desktop did not provide its App Tools pipe")
        self.caller_thread = os.environ.get("CODEX_THREAD_ID")
        if not self.caller_thread:
            raise RuntimeError("The desktop did not provide executor thread metadata")
        server_env = os.environ.copy()
        if minimal_env:
            server_env = {key: value for key, value in server_env.items() if not key.startswith("CODEX_") or key == "CODEX_APP_TOOLS_PIPE_PATH"}
        self.process = subprocess.Popen(
            [str(node), str(server)],
            cwd=str(PROJECT_ROOT),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            env=server_env,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        self.messages: queue.Queue = queue.Queue()
        self.stderr: list[str] = []
        self.next_id = 0
        self.calls: list[dict] = []
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()
        self.initialization = self.request(
            "initialize",
            {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "discodex-probe", "version": "0.1.0"},
            },
        )
        self.notify("notifications/initialized", {})

    def _read_stdout(self):
        for line in self.process.stdout:
            try:
                self.messages.put(json.loads(line))
            except json.JSONDecodeError:
                self.messages.put({"probeError": "Non-JSON MCP output"})
        self.messages.put({"probeError": "MCP stdout closed"})

    def _read_stderr(self):
        for line in self.process.stderr:
            self.stderr.append(line.rstrip())

    def notify(self, method, params):
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", "method": method, "params": params}) + "\n")
        self.process.stdin.flush()

    def request(self, method, params, timeout=30):
        self.next_id += 1
        request_id = self.next_id
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}) + "\n")
        self.process.stdin.flush()
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            response = self.messages.get(timeout=max(0.01, deadline - time.monotonic()))
            if "probeError" in response:
                raise RuntimeError(response["probeError"])
            if response.get("id") != request_id:
                if "method" in response and "id" in response:
                    raise RuntimeError("MCP requested interactive input; probe stopped")
                continue
            if "error" in response:
                return {"protocolError": response["error"]}
            return response.get("result")
        raise TimeoutError(f"MCP {method} timed out")

    def tool(self, name, arguments, *, metadata=True, allow_send=False):
        if name not in READ_TOOLS and not (allow_send and name == "send_message_to_thread"):
            raise RuntimeError(f"Probe does not allow tool {name}")
        params = {"name": name, "arguments": arguments}
        if metadata:
            params["_meta"] = {"openai/threadId": self.caller_thread}
        started = time.monotonic()
        result = self.request("tools/call", params, timeout=45)
        self.calls.append({"tool": name, "durationSeconds": round(time.monotonic() - started, 3), "error": bool(result.get("isError") or result.get("protocolError"))})
        return result

    def close(self):
        if self.process.poll() is None:
            self.process.stdin.close()
            try:
                self.process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.process.terminate()
                self.process.wait(timeout=3)


def decoded_tool(result):
    if result.get("isError") or result.get("protocolError"):
        return result
    parts = [item["text"] for item in result.get("content", []) if item.get("type") == "text"]
    if len(parts) == 1:
        try:
            return json.loads(parts[0])
        except json.JSONDecodeError:
            pass
    return {"text": "\n".join(parts)}


def normalized_path(value):
    return str(value).removeprefix("\\\\?\\").replace("\\", "/").rstrip("/").casefold()


def verify_target(thread_id, codex_home):
    connection = sqlite3.connect((codex_home / "state_5.sqlite").as_uri() + "?mode=ro", uri=True)
    connection.execute("pragma query_only=on")
    row = connection.execute("select cwd, archived from threads where id=?", (thread_id,)).fetchone()
    connection.close()
    fixture_file = PROJECT_ROOT / "tests/evidence/test-session.json"
    fixture = json.loads(fixture_file.read_text(encoding="utf-8")) if fixture_file.is_file() else {}
    expected_root = fixture.get("cwd") if fixture.get("threadId") == thread_id else str(PROJECT_ROOT)
    if row is None or row[1] or normalized_path(row[0]) != normalized_path(expected_root):
        raise RuntimeError("Test target must be in this project or the explicitly created test fixture")
    return normalized_path(expected_root)


def inspect(client, codex_home):
    catalog = client.request("tools/list", {})
    tools = catalog.get("tools", [])
    relevant = [t for t in tools if t.get("name") in READ_TOOLS | {"send_message_to_thread"}]
    without_metadata = client.tool("list_threads", {"limit": 1}, metadata=False)
    listing_result = client.tool("list_threads", {"limit": 20})
    listing = decoded_tool(listing_result)
    matching = [t for t in listing.get("threads", []) if normalized_path(t.get("cwd", "")) == normalized_path(PROJECT_ROOT)]
    read_result = client.tool("read_thread", {"threadId": client.caller_thread, "turnLimit": 1, "maxOutputCharsPerItem": 200, "includeOutputs": False})
    read = decoded_tool(read_result)
    return {
        "mode": "inspect",
        "protocol": client.initialization.get("protocolVersion"),
        "server": client.initialization.get("serverInfo"),
        "tools": [{"name": t["name"], "inputSchema": t.get("inputSchema")} for t in relevant],
        "allToolNames": [t["name"] for t in tools],
        "withoutCallerMetadata": without_metadata,
        "projectThreads": [{"id": t["id"], "hostId": t.get("hostId"), "status": t.get("status")} for t in matching],
        "readSucceeded": read.get("thread", {}).get("id") == client.caller_thread,
        "readError": read_result if read_result.get("isError") or read_result.get("protocolError") else None,
    }


def history_connection(codex_home):
    connection = sqlite3.connect((codex_home / "thread_history_1.sqlite").as_uri() + "?mode=ro", uri=True, timeout=2)
    connection.execute("pragma query_only=on")
    return connection


def user_text(item):
    if item.get("type") == "userMessage":
        return "\n".join(part.get("text", "") for part in item.get("content", []) if part.get("type") == "text")
    if item.get("type") == "functionCallOutput" and item.get("name") == "send_message_to_thread" and item.get("namespace") == "codex_app":
        payload = item.get("output", "")
        start, end = payload.find("<input>"), payload.rfind("</input>")
        if payload.startswith("<codex_delegation>") and start >= 0 and end >= start:
            return payload[start + len("<input>"):end]
    return None


def response_matches(text, expected):
    if text is None:
        return False
    if isinstance(expected, dict):
        try:
            return json.loads(text.strip()) == expected
        except json.JSONDecodeError:
            return False
    return text.strip() == expected


def find_native_item(client, target, host_id, item_id):
    cursor = None
    for page in range(1, 7):
        arguments = {"threadId": target, "turnLimit": 3, "maxOutputCharsPerItem": 10000, "includeOutputs": False}
        if host_id is not None:
            arguments["hostId"] = host_id
        if cursor is not None:
            arguments["cursor"] = cursor
        result = decoded_tool(client.tool("read_thread", arguments))
        item = next((item for turn in result.get("turns", []) for item in turn.get("items", []) if item.get("id") == item_id), None)
        if item is not None:
            return item, page
        cursor = result.get("page", {}).get("nextCursor")
        if not cursor:
            break
    return None, page


def observe_request(codex_home, thread_id, prompt, baseline, expected, started, timeout=150):
    observations = []
    previous = None
    deadline = time.monotonic() + timeout
    turn_id = None
    matched_id = None
    matched_type = None
    progress = {}
    progress_before_completion = False
    while time.monotonic() < deadline:
        connection = history_connection(codex_home)
        if turn_id is None:
            rows = connection.execute(
                "select turn_id,item_id,item_json from thread_items where thread_id=? and rollout_ordinal>? and item_type in ('userMessage','functionCallOutput') order by rollout_ordinal",
                (thread_id, baseline),
            ).fetchall()
            for candidate_turn, candidate_id, data in rows:
                parsed = json.loads(data)
                if user_text(parsed) == prompt:
                    turn_id, matched_id = candidate_turn, candidate_id
                    matched_type = parsed.get("type")
                    break
        turn = None
        if turn_id:
            turn = connection.execute(
                "select status,final_agent_item_id from thread_turns where thread_id=? and turn_id=?",
                (thread_id, turn_id),
            ).fetchone()
        status = turn[0] if turn else "awaiting_persisted_input"
        if turn_id:
            for item_id, raw in connection.execute(
                "select item_id,item_json from thread_items where thread_id=? and turn_id=? and item_type='agentMessage' order by rollout_ordinal",
                (thread_id, turn_id),
            ):
                item = json.loads(raw)
                if item.get("phase") == "commentary":
                    progress[item_id] = item.get("text", "")
                    if status == "inProgress":
                        progress_before_completion = True
        state = (turn_id, status)
        if state != previous:
            observations.append({"elapsedSeconds": round(time.monotonic() - started, 3), "turnId": turn_id, "status": status})
            previous = state
        if turn and status in {"completed", "failed", "interrupted"}:
            final = None
            if turn[1]:
                row = connection.execute(
                    "select item_json from thread_items where thread_id=? and turn_id=? and item_id=?",
                    (thread_id, turn_id, turn[1]),
                ).fetchone()
                if row:
                    final = json.loads(row[0])
            connection.close()
            text = final.get("text", "") if final else None
            return {
                "turnId": turn_id,
                "inputItemId": matched_id,
                "inputItemType": matched_type,
                "inputRoundTripExact": matched_id is not None,
                "status": status,
                "finalItemId": turn[1],
                "finalText": text,
                "expectedResponse": expected,
                "passed": status == "completed" and response_matches(text, expected),
                "progressMessages": list(progress.values()),
                "progressSeenBeforeCompletion": progress_before_completion,
                "observations": observations,
                "elapsedSeconds": round(time.monotonic() - started, 3),
            }
        connection.close()
        time.sleep(0.4)
    return {"passed": False, "error": "Timed out waiting for matching completed turn", "turnId": turn_id, "observations": observations}


def echo(client, codex_home, target, custom_prompt=None, custom_expected=None):
    expected_root = verify_target(target, codex_home)
    if target == client.caller_thread:
        raise RuntimeError("Echo must use an explicitly authorized separate test chat")
    listing = decoded_tool(client.tool("list_threads", {"limit": 50}))
    target_summary = next((t for t in listing.get("threads", []) if t.get("id") == target), None)
    if target_summary is None or normalized_path(target_summary.get("cwd", "")) != expected_root:
        raise RuntimeError("Test chat must be returned by the app with its verified workspace")
    host_id = target_summary.get("hostId")
    if target_summary.get("status") not in {"idle", "notLoaded"}:
        raise RuntimeError("Test chat must be idle before echo test")
    connection = history_connection(codex_home)
    baseline = connection.execute("select coalesce(max(rollout_ordinal),-1) from thread_items where thread_id=?", (target,)).fetchone()[0]
    connection.close()
    marker = custom_expected if custom_expected is not None else "DISCODEX_PONG_" + uuid.uuid4().hex[:12]
    prompt = custom_prompt if custom_prompt is not None else (
        "사용자가 승인한 discodex 기존 세션 왕복 테스트입니다. 도구 호출이나 파일 변경 없이 아래 응답 문자열만 최종 답변으로 출력하세요.\n"
        '입력 보존 검사: 한글 / "큰따옴표" / \'작은따옴표\' / `backtick` / $literal / \\path\n'
        f"응답 문자열: {marker}"
    )
    started = time.monotonic()
    arguments = {"threadId": target, "prompt": prompt}
    if host_id is not None:
        arguments["hostId"] = host_id
    sent = client.tool("send_message_to_thread", arguments, allow_send=True)
    if sent.get("isError") or sent.get("protocolError"):
        return {"mode": "echo", "targetThreadId": target, "passed": False, "sendResult": sent}
    observed = observe_request(codex_home, target, prompt, baseline, marker, started)
    matched_final, read_pages = find_native_item(client, target, host_id, observed.get("finalItemId"))
    observed["nativeReadPages"] = read_pages
    observed["nativeReadMatchesDatabase"] = matched_final is not None and matched_final.get("text") == observed.get("finalText")
    observed["passed"] = observed.get("passed", False) and observed["nativeReadMatchesDatabase"]
    return {
        "mode": "echo",
        "targetThreadId": target,
        "hostId": host_id,
        "baselineOrdinal": baseline,
        "promptSha256": hashlib.sha256(prompt.encode()).hexdigest(),
        "sendResult": decoded_tool(sent),
        **observed,
    }


def context_test(client, codex_home, target):
    token = "DISCODEX_CONTEXT_" + uuid.uuid4().hex[:12]
    acknowledgement = "DISCODEX_CONTEXT_SAVED"
    first = echo(
        client, codex_home, target,
        f"합성 세션 맥락 테스트입니다. 테스트 기억값은 {token} 입니다. 파일이나 도구를 사용하지 말고 대화 맥락에만 기억하세요. 지금은 {acknowledgement} 한 줄만 답하세요.",
        acknowledgement,
    )
    if not first.get("passed"):
        return {"mode": "context", "passed": False, "seed": first}
    second = echo(
        client, codex_home, target,
        "직전 요청에 담긴 테스트 기억값을 도구나 파일 조회 없이 그대로 한 줄로 답하세요.",
        token,
    )
    return {"mode": "context", "passed": second.get("passed", False), "seed": first, "recall": second}


def create_png(path, quadrants):
    colors = {"red": (255, 0, 0), "green": (0, 255, 0), "blue": (0, 0, 255), "yellow": (255, 255, 0)}
    size = 80
    rows = []
    for y in range(size):
        row = bytearray([0])
        for x in range(size):
            index = (2 if y >= size // 2 else 0) + (1 if x >= size // 2 else 0)
            row.extend(colors[quadrants[index]])
        rows.append(bytes(row))
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(b"".join(rows))) + chunk(b"IEND", b""))


def media_test(client, codex_home, target):
    case_id = uuid.uuid4().hex[:12]
    fixture = PROJECT_ROOT / "tests/fixtures" / ("media-" + case_id)
    fixture.mkdir(parents=True, exist_ok=False)
    image_path, text_path, output_path = fixture / "input.png", fixture / "input.txt", fixture / "result.txt"
    quadrants = ["red", "green", "blue", "yellow"]
    random.SystemRandom().shuffle(quadrants)
    create_png(image_path, quadrants)
    token = "DISCODEX_FILE_" + case_id
    text_path.write_text(token + "\n", encoding="utf-8")
    expected_output = "RESULT_" + token
    progress_marker = "DISCODEX_MEDIA_PROGRESS_" + case_id
    expected = {"token": token, "quadrants": quadrants, "output_path": output_path.as_posix()}
    prompt = (
        "사용자가 승인한 합성 파일·이미지 연동 테스트입니다. 지정된 두 입력 파일만 읽고 지정된 결과 파일 하나만 생성하세요.\n"
        f"먼저 진행 상황 메시지에 {progress_marker} 를 출력하세요.\n"
        f"텍스트 입력: {text_path}\n이미지 입력: {image_path}\n"
        "텍스트 파일을 읽고, view_image 도구로 PNG를 실제로 열어 색을 판독하세요. 사분면 순서는 왼쪽 위, 오른쪽 위, 왼쪽 아래, 오른쪽 아래이며 색 이름은 소문자 영어로 답하세요.\n"
        f"결과 파일: {output_path}\n결과 파일 내용은 RESULT_ 뒤에 텍스트 파일의 토큰을 붙인 한 줄입니다.\n"
        "최종 답변은 token(텍스트 파일의 토큰), quadrants(색 이름 4개 배열), output_path(결과 파일 절대 경로, / 구분자) 세 키의 JSON 객체만 출력하세요."
    )
    outcome = echo(client, codex_home, target, prompt, expected)
    output_matches = output_path.is_file() and output_path.read_text(encoding="utf-8-sig").strip() == expected_output
    connection = history_connection(codex_home)
    tools = []
    for kind, raw in connection.execute("select item_type,item_json from thread_items where thread_id=? and turn_id=? order by rollout_ordinal", (target, outcome.get("turnId"))):
        item = json.loads(raw)
        if kind in {"commandExecution", "imageView", "dynamicToolCall", "functionCall"}:
            tools.append({key: item[key] for key in ["type", "id", "tool", "name", "path", "status", "arguments"] if key in item})
    connection.close()
    return {
        **outcome,
        "mode": "media",
        "fixtureDirectory": str(fixture),
        "imageSha256": hashlib.sha256(image_path.read_bytes()).hexdigest(),
        "outputFileMatches": output_matches,
        "progressMarkerObserved": any(progress_marker in text for text in outcome.get("progressMessages", [])),
        "toolEvidence": tools,
        "passed": outcome.get("passed", False) and output_matches,
    }


def approval_probe(client, codex_home, target):
    verify_target(target, codex_home)
    catalog = client.request("tools/list", {})
    names = [tool["name"] for tool in catalog.get("tools", [])]
    read = decoded_tool(client.tool("read_thread", {"threadId": target, "hostId": "local", "turnLimit": 1, "maxOutputCharsPerItem": 500, "includeOutputs": False}))
    wait_result = client.tool("wait_threads", {"targets": [{"threadId": target, "hostId": "local"}], "timeoutMs": 0})
    status = read.get("thread", {}).get("status", {})
    return {
        "mode": "approval",
        "targetThreadId": target,
        "nativeStatus": status,
        "waitingOnApprovalObserved": "waitingOnApproval" in status.get("activeFlags", []),
        "advertisedToolCount": len(names),
        "approvalOrInterruptToolNames": [name for name in names if any(word in name for word in ["approval", "interrupt", "stop_thread", "respond_to_request"])],
        "progressMessages": [item.get("text", "") for turn in read.get("turns", []) for item in turn.get("items", []) if item.get("type") == "agentMessage" and item.get("phase") == "commentary"],
        "waitResult": decoded_tool(wait_result),
    }


def fixture_quadrants(path):
    data = path.read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise RuntimeError("Expected the generated PNG fixture")
    offset, compressed, width, height = 8, bytearray(), None, None
    while offset < len(data):
        length = struct.unpack(">I", data[offset:offset + 4])[0]
        kind = data[offset + 4:offset + 8]
        payload = data[offset + 8:offset + 8 + length]
        if kind == b"IHDR":
            width, height = struct.unpack(">II", payload[:8])
        elif kind == b"IDAT":
            compressed.extend(payload)
        offset += 12 + length
    pixels = zlib.decompress(compressed)
    colors = {(255, 0, 0): "red", (0, 255, 0): "green", (0, 0, 255): "blue", (255, 255, 0): "yellow"}
    result = []
    for x, y in [(width // 4, height // 4), (3 * width // 4, height // 4), (width // 4, 3 * height // 4), (3 * width // 4, 3 * height // 4)]:
        row_offset = y * (1 + width * 3)
        if pixels[row_offset] != 0:
            raise RuntimeError("Unexpected fixture PNG filter")
        start = row_offset + 1 + x * 3
        result.append(colors[tuple(pixels[start:start + 3])])
    return result


def recover_media(client, codex_home, target):
    verify_target(target, codex_home)
    prior = json.loads((PROJECT_ROOT / "tests/evidence/desktop-mcp-media.json").read_text(encoding="utf-8"))
    if prior.get("targetThreadId") != target:
        raise RuntimeError("Recovery target differs from the original test")
    fixture = Path(prior["fixtureDirectory"]).resolve()
    fixture.relative_to(PROJECT_ROOT / "tests/fixtures")
    token = (fixture / "input.txt").read_text(encoding="utf-8").strip()
    output_path = fixture / "result.txt"
    expected = {"token": token, "quadrants": fixture_quadrants(fixture / "input.png"), "output_path": output_path.as_posix()}
    connection = history_connection(codex_home)
    prompt = None
    for raw, in connection.execute("select item_json from thread_items where thread_id=? and turn_id=? and item_type='functionCallOutput'", (target, prior["turnId"])):
        candidate = user_text(json.loads(raw))
        if candidate and str(fixture) in candidate:
            prompt = candidate
            break
    connection.close()
    if prompt is None:
        raise RuntimeError("Original media input not found")
    outcome = observe_request(codex_home, target, prompt, prior["baselineOrdinal"], expected, time.monotonic(), timeout=90)
    native_final, read_pages = find_native_item(client, target, "local", outcome.get("finalItemId"))
    native_matches = native_final is not None and native_final.get("text") == outcome.get("finalText")
    output_matches = output_path.is_file() and output_path.read_text(encoding="utf-8-sig").strip() == "RESULT_" + token
    connection = history_connection(codex_home)
    original_timing = connection.execute("select started_at,completed_at from thread_turns where thread_id=? and turn_id=?", (target, outcome.get("turnId"))).fetchone()
    tools = []
    for kind, raw in connection.execute("select item_type,item_json from thread_items where thread_id=? and turn_id=? order by rollout_ordinal", (target, outcome.get("turnId"))):
        item = json.loads(raw)
        if kind in {"commandExecution", "imageView", "dynamicToolCall", "functionCall"}:
            tools.append({key: item[key] for key in ["type", "id", "tool", "name", "path", "status"] if key in item})
    connection.close()
    approval = json.loads((PROJECT_ROOT / "tests/evidence/desktop-mcp-approval.json").read_text(encoding="utf-8"))
    progress_live = approval.get("waitingOnApprovalObserved") is True and bool(approval.get("progressMessages"))
    return {
        **outcome,
        "mode": "recover-media",
        "targetThreadId": target,
        "recoveredOriginalRequest": True,
        "testMessageResent": False,
        "manualAppApprovalRequired": True,
        "elapsedSecondsIsRecoveryOnly": True,
        "originalTurnWallSecondsIncludingApproval": (original_timing[1] - original_timing[0]) if original_timing and all(value is not None for value in original_timing) else None,
        "fixtureDirectory": str(fixture),
        "nativeReadMatchesDatabase": native_matches,
        "nativeReadPages": read_pages,
        "outputFileMatches": output_matches,
        "progressSeenBeforeCompletion": progress_live or outcome.get("progressSeenBeforeCompletion", False),
        "toolEvidence": tools,
        "passed": outcome.get("passed", False) and native_matches and output_matches and any(t.get("type") == "imageView" for t in tools),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["inspect", "echo", "context", "media", "approval", "recover-media"])
    parser.add_argument("--target", help="Explicitly authorized separate test chat in this project")
    parser.add_argument("--minimal-env", action="store_true", help="Pass only the app pipe among CODEX_* variables to the MCP server")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--server", type=Path, default=Path(os.environ["USERPROFILE"]) / ".codex/plugins/cache/openai-bundled/codex-app-tools/26.1106.51428/server.mjs")
    args = parser.parse_args()
    codex_home = Path(os.environ["USERPROFILE"]) / ".codex"
    result = {"startedAtUtc": datetime.now(timezone.utc).isoformat(), "transport": "bundled_desktop_app_tools_mcp_stdio", "serverSha256": hashlib.sha256(args.server.read_bytes()).hexdigest(), "spawnsAppServer": False, "minimalMcpEnvironment": args.minimal_env}
    client = None
    try:
        client = McpClient(args.server, minimal_env=args.minimal_env)
        if args.mode == "inspect":
            result.update(inspect(client, codex_home))
        elif args.target:
            operation = {"echo": echo, "context": context_test, "media": media_test, "approval": approval_probe, "recover-media": recover_media}[args.mode]
            result.update(operation(client, codex_home, args.target))
        else:
            raise RuntimeError("This test needs --target from an explicitly authorized test chat")
    except Exception as error:
        result["error"] = f"{type(error).__name__}: {error}"
    finally:
        if client:
            result["calls"] = client.calls
            client.close()
    output = args.output.resolve()
    output.relative_to(PROJECT_ROOT)
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"output": str(output), "readSucceeded": result.get("readSucceeded"), "passed": result.get("passed"), "error": result.get("error"), "calls": result.get("calls")}, ensure_ascii=False))
    return int("error" in result or result.get("passed") is False)


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8")
    raise SystemExit(main())
