"""Test an additional App Tools message while the same session is working."""

from datetime import datetime, timezone
import argparse
import json
import os
from pathlib import Path
import sys
import time
import uuid

from desktop_mcp_probe import (
    McpClient,
    PROJECT_ROOT,
    decoded_tool,
    find_native_item,
    history_connection,
    user_text,
    verify_target,
)


def input_records(connection, target, baseline, prompts):
    found = {}
    for turn_id, item_id, raw in connection.execute(
        "select turn_id,item_id,item_json from thread_items where thread_id=? and rollout_ordinal>? and item_type in ('userMessage','functionCallOutput') order by rollout_ordinal",
        (target, baseline),
    ):
        text = user_text(json.loads(raw))
        for label, prompt in prompts.items():
            if text == prompt:
                found[label] = {"turnId": turn_id, "inputItemId": item_id}
    return found


def turn_state(connection, target, turn_id):
    row = connection.execute(
        "select status,final_agent_item_id from thread_turns where thread_id=? and turn_id=?",
        (target, turn_id),
    ).fetchone()
    if row is None:
        return None
    text = None
    if row[1]:
        item = connection.execute(
            "select item_json from thread_items where thread_id=? and turn_id=? and item_id=?",
            (target, turn_id, row[1]),
        ).fetchone()
        text = json.loads(item[0]).get("text") if item else None
    return {"status": row[0], "finalItemId": row[1], "finalText": text}


def run(client, codex_home, target):
    verify_target(target, codex_home)
    if target == client.caller_thread:
        raise RuntimeError("Use the explicitly created separate test chat")
    initial = decoded_tool(client.tool("read_thread", {"threadId": target, "hostId": "local", "turnLimit": 1, "maxOutputCharsPerItem": 100, "includeOutputs": False}))
    if initial.get("thread", {}).get("status", {}).get("type") != "idle":
        raise RuntimeError("Test chat must be idle")
    connection = history_connection(codex_home)
    baseline = connection.execute("select coalesce(max(rollout_ordinal),-1) from thread_items where thread_id=?", (target,)).fetchone()[0]
    connection.close()
    token = uuid.uuid4().hex[:12]
    progress = "DISCODEX_STEER_STARTED_" + token
    original = "DISCODEX_STEER_ORIGINAL_" + token
    changed = "DISCODEX_STEER_CHANGED_" + token
    first = (
        "사용자가 승인한 합성 steer 테스트입니다. 파일을 만들거나 변경하지 마세요.\n"
        f"먼저 진행 상황 메시지로 {progress} 를 알리세요.\n"
        "그 다음 exec_command 도구에서 PowerShell Start-Sleep -Seconds 8 을 실행해 8초 대기하세요. 이 명령은 파일을 변경하지 않습니다.\n"
        f"추가 입력이 없으면 대기 후 최종 답변으로 {original} 한 줄만 출력하세요. 대기 중 추가 입력이 오면 그 지시를 반영하세요."
    )
    additional = (
        "현재 진행 중인 합성 steer 테스트의 방향 변경입니다. 진행 중인 대기는 완료해도 됩니다.\n"
        f"최종 응답 문자열을 {changed} 로 바꿔 이 문자열 한 줄만 출력하세요. 파일 변경이나 별도 추가 작업은 하지 마세요."
    )
    prompts = {"first": first, "additional": additional}
    started = time.monotonic()
    first_ack = client.tool("send_message_to_thread", {"threadId": target, "hostId": "local", "prompt": first}, allow_send=True)
    if first_ack.get("isError") or first_ack.get("protocolError"):
        return {"passed": False, "error": "First input failed", "ack": first_ack}
    gate = None
    first_turn = None
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        connection = history_connection(codex_home)
        records = input_records(connection, target, baseline, prompts)
        first_turn = records.get("first", {}).get("turnId")
        state = turn_state(connection, target, first_turn) if first_turn else None
        progress_seen = False
        if first_turn:
            for raw, in connection.execute("select item_json from thread_items where thread_id=? and turn_id=? and item_type='agentMessage'", (target, first_turn)):
                item = json.loads(raw)
                progress_seen |= item.get("phase") == "commentary" and progress in item.get("text", "")
        connection.close()
        if state and state["status"] == "inProgress" and progress_seen:
            gate = {"turnId": first_turn, "status": state["status"], "progressMarkerObserved": True, "elapsedSeconds": round(time.monotonic() - started, 3)}
            break
        if state and state["status"] != "inProgress":
            return {"passed": False, "error": "First turn ended before the active-work gate", "state": state}
        time.sleep(0.2)
    if gate is None:
        return {"passed": False, "error": "No active-work gate observed"}
    additional_ack = client.tool("send_message_to_thread", {"threadId": target, "hostId": "local", "prompt": additional}, allow_send=True)
    if additional_ack.get("isError") or additional_ack.get("protocolError"):
        return {"passed": False, "error": "Additional input failed", "activeGate": gate, "ack": additional_ack}
    deadline = time.monotonic() + 90
    records, states = {}, {}
    while time.monotonic() < deadline:
        connection = history_connection(codex_home)
        records = input_records(connection, target, baseline, prompts)
        states = {label: turn_state(connection, target, record["turnId"]) for label, record in records.items()}
        connection.close()
        if "additional" in states and all(state and state["status"] in {"completed", "failed", "interrupted"} for state in states.values()):
            break
        time.sleep(0.3)
    same_turn = records.get("first", {}).get("turnId") == records.get("additional", {}).get("turnId") and "additional" in records
    final = states.get("additional", {}) or {}
    native, pages = find_native_item(client, target, "local", final.get("finalItemId"))
    native_matches = native is not None and native.get("text") == final.get("finalText")
    post = decoded_tool(client.tool("read_thread", {"threadId": target, "hostId": "local", "turnLimit": 1, "maxOutputCharsPerItem": 100, "includeOutputs": False}))
    return {
        "targetThreadId": target,
        "activeGate": gate,
        "firstAck": decoded_tool(first_ack),
        "additionalAck": decoded_tool(additional_ack),
        "inputs": records,
        "turns": states,
        "sameTurn": same_turn,
        "classification": "steered_same_turn" if same_turn else "separate_turn_or_unresolved",
        "expectedChangedResponse": changed,
        "nativeReadMatchesDatabase": native_matches,
        "nativeReadPages": pages,
        "postStatus": post.get("thread", {}).get("status"),
        "elapsedSeconds": round(time.monotonic() - started, 3),
        "passed": same_turn and final.get("status") == "completed" and final.get("finalText", "").strip() == changed and native_matches,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    fixture = json.loads((PROJECT_ROOT / "tests/evidence/test-session.json").read_text(encoding="utf-8"))
    codex_home = Path(os.environ["USERPROFILE"]) / ".codex"
    server = codex_home / "plugins/cache/openai-bundled/codex-app-tools/26.1106.51428/server.mjs"
    result = {"startedAtUtc": datetime.now(timezone.utc).isoformat(), "transport": "bundled_desktop_app_tools_mcp_stdio", "spawnsAppServer": False}
    client = None
    try:
        client = McpClient(server, minimal_env=True)
        result.update(run(client, codex_home, fixture["threadId"]))
    except Exception as error:
        result.update({"passed": False, "error": f"{type(error).__name__}: {error}"})
    finally:
        if client:
            result["calls"] = client.calls
            client.close()
    output = args.output.resolve()
    output.relative_to(PROJECT_ROOT)
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({key: result.get(key) for key in ["passed", "classification", "sameTurn", "elapsedSeconds", "error", "postStatus"]}, ensure_ascii=False))
    return int(not result.get("passed"))


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8")
    raise SystemExit(main())
