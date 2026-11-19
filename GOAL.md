---
role: "Codex App Server 대상 Rust 브릿지 구현 지시서"
usage: "아래 순서로 기존 백엔드를 제거하고 새로 구현한다. 동작·저장 위치·통과 기준을 바꾸면 요구사항·용어·로그도 함께 갱신한다."
---

# discodex 구현 지시서

기준일: 2026-11-18, KST. 제품 요구는 [요구사항](wiki/REQUIREMENT.md), 표시명과 식별자는 [용어](wiki/TERMS.md), 결정 이력은 [로그](wiki/LOG.md)를 따른다. 현재 추가 목표는 I절의 Discord 작업 스레드와 요청 대기열이며, 이전 단일 메시지 동작은 기존 턴에만 유지한다.

**기존 Discord 연결부를 재사용하고, 실행 중인 로컬 Codex App Server 데몬을 사용하는 Rust 브릿지로 구현한다. 봇 운영 데이터는 `%LOCALAPPDATA%\discodex`에 모으고, Discord 대화마다 프로젝트와 선택 세션을 분리한다.**

대화별 프로젝트·세션 지정(schema v3)은 이전 H 단계에서 완료했다. 그 당시 자동·실제 검증 이력은 아래 H 기록과 [로그](wiki/LOG.md)에 보존한다. 현재 작업은 Discord 작업 스레드와 요청 대기열(I 단계)이다.

이전 기능 기준과 각 배포의 PID/hash는 시간별 기록이므로 현재 실행 상태로 보지 않는다. 최신 소스 검사·실행 파일은 9절 I에 기록한다. 기존 기능의 실제 daemon·Discord 검증은 A–H 기록과 [wiki/LOG.md](wiki/LOG.md)에서 확인한다.

상태 반응은 6.3절의 의미와 조합을 따른다. 집합이 바뀌면 빠지는 반응을 모두 먼저 삭제하고 새 반응을 추가한다. 상세한 과거 배포 증거는 [wiki/LOG.md](wiki/LOG.md)에서 본다.

## 1. 목표와 운영 전제

모달 변경의 최소 Rust 버전 검사는 `rustc 1.89.0`에서 `cargo +1.89.0 check --locked`로 통과했다. Serenity 0.12.5의 deprecation 경고 3개가 남아 있으며, 모달 Discord 왕복은 테스트 세션과 채널이 지정되지 않아 검증하지 않았다.

이전 fast-release PID·hash와 Discord 왕복 상태는 현재 실행 상태를 뜻하지 않는다. 서버 작업 스레드와 대기열은 새 바이너리에 포함되고 실제 Discord 전용 채널 왕복은 아직 하지 않았다. 세션 목록은 App Server 연결 시 캐시해 `/use`·`/send` 모달에서 재사용하며 `thread/list`의 `name`·`preview`를 표시한다.

- 첫 대상은 Windows x86_64다. `discodex.exe`는 Rust 실행 파일 하나로 빌드한다.
- 같은 PC·사용자 계정에서 실행 중인 App Server 데몬에 연결한다. 데몬과 설치된 네이티브 `codex.exe`는 운영 의존성으로 인정한다. Node·Python을 브릿지의 런타임 의존성으로 추가하지 않는다.
- 봇은 여러 프로젝트를 담당한다. 각 Discord DM·채널이 중앙 설정의 기본 프로젝트를 사용하며, 권한 있는 사용자는 `/project set`으로 해당 대화의 프로젝트를 바꾼다. CLI 명령의 실행 디렉터리와 프로젝트는 무관하고 `--project` 옵션은 제공하지 않는다.
- 기존 Discord의 Gateway·인증·허용 목록·명령·텍스트 분할·명시적 파일 발신을 살린다. 세션 조작, 턴 관찰, 요청 귀속과 복구는 App Server 프로토콜에 맞춰 다시 작성한다.
- 데몬은 공유 외부 프로세스다. 브릿지는 데몬의 시작·종료·재시작·설치·업데이트·로그인을 수행하지 않는다. 연결 실패 시 상태를 알리고 재연결하며, 별도 App Server를 띄우는 대체 경로를 만들지 않는다.
- Full Access 운영을 유지한다. 새 세션과 명시적으로 재개하는 세션에는 해당 버전의 `approvalPolicy: "never"`, `sandbox: "danger-full-access"`를 적용한다. 서버의 관리 정책이 거부하면 실패를 표시한다. 데몬 전체의 기본 정책을 변경하지 않는다.
- 승인 버튼·승인 응답 UI·사용자의 실제 작업 중단 명령·원격 호스트·웹 관리 화면은 이번 구현 범위에서 제외한다.
- 기존 Desktop 채팅의 자동 이관이나 GUI와의 동일 세션 보장은 요구하지 않는다. 목록·재개 대상은 연결된 데몬의 공식 API로 조회할 수 있고 현재 프로젝트에 속하는 세션이다.

## 2. 확인한 근거와 남은 검증

### 2.1 현재 로컬 환경

2026-11-16에 수행한 읽기 전용 확인 결과다. 개인 경로는 현재 환경의 관찰값이며 배포 코드에 고정하지 않는다.

| 항목 | 확인 결과 |
| --- | --- |
| `codex app-server daemon version` | `status=running`, `backend=pid`, CLI·관리 패키지·실행 서버 모두 `0.169.0` |
| 관리 실행 파일 | `C:\Users\Moon\.codex\packages\app-server-daemon\current\bin\codex.exe` |
| 제어 소켓 | `C:\Users\Moon\.codex\app-server-control\app-server-control.sock` |
| 공식 proxy | 위 네이티브 실행 파일의 `app-server proxy --sock <socketPath>` 사용 가능 |
| 실제 프로토콜 연결 | HTTP WebSocket Upgrade → `initialize` → `initialized` 통과 |
| 읽기 요청 | `account/read`의 `refreshToken=false`, 프로젝트 `cwd`로 제한한 `thread/list` 통과 |
| 로컬 프로토콜 자료 | 실행 서버와 같은 `0.169.0` 바이너리에서 JSON Schema 생성 |

근거는 [읽기 전용 연결 기록](.discodex/evidence/planning-daemon-readonly.json), 생성 스키마는 [로컬 프로토콜 폴더](.discodex/protocol/0.169.0/)에 있다. 이 파일들은 운영·조사 자료이므로 Git에 넣지 않는다. 최초 JSONL 시도 두 건은 WebSocket Upgrade를 빠뜨린 잘못된 클라이언트 시도로 기록했으며 데몬 장애 근거가 아니다.

위 표와 최초 읽기 전용 기록은 구현 전 환경 조사 결과다. 이후 Rust 구현을 실제 daemon `0.169.0`에 연결해 합성 세션 생성·입력·맥락 유지·같은 턴 steer, BridgeService `/new` 입력과 SQLite의 실제 item/turn ID 귀속, proxy 종료 후 daemon 생존을 확인했다. 해당 실행의 상세 증거와 남은 관문은 9절에 기록한다. Discord 왕복 및 재연결·재시작 복구는 아직 검증하지 않았다.

### 2.2 구현 시 사용할 기준 자료

- [공식 App Server 안내](https://developers.openai.com/codex/app-server/): 메서드와 이벤트의 개요를 확인한다.
- [공식 daemon 문서](https://github.com/openai/codex/blob/main/codex-rs/app-server-daemon/README.md): 관리 데몬의 발견·버전·공유 동작을 확인한다.
- [공식 proxy 구현](https://github.com/openai/codex/blob/main/codex-rs/stdio-to-uds/src/lib.rs): proxy는 stdin/stdout과 제어 소켓 사이의 바이트 전달임을 확인한다.
- [공식 제어 소켓 클라이언트](https://github.com/openai/codex/blob/main/codex-rs/app-server-daemon/src/client.rs): WebSocket Upgrade와 초기화 방식을 확인한다.
- 필드·필수값·열거형은 **실제 실행 데몬과 같은 버전에서 생성한 JSON Schema**를 기준으로 한다. upstream `main`의 새 필드를 설치 버전에 있다고 가정하지 않는다.

## 3. 기존 구현 제거와 Discord 재사용 범위

### 3.1 삭제·재작성 목록

| 현재 대상 | 구현 지시 |
| --- | --- |
| [src/app_tools.rs](src/app_tools.rs) | 파일 전체 삭제. native App Tools pipe·도구 목록·호출자 thread/host/call 문맥·schema 호환 코드·기존 doctor/probe를 제거한다. |
| [src/history.rs](src/history.rs) | 파일 전체 삭제. 앱 DB·JSONL·delegation 출력·prompt 일치로 입력을 찾는 관찰 코드를 제거한다. |
| [src/discord.rs](src/discord.rs) | Discord 전송 기능을 추출해 재사용한다. `AppToolsClient`, history 경로, 프로젝트 등록 조회, 이력 polling, caller 상태 확인, 기존 관찰·복구 루프를 제거한다. |
| [src/store.rs](src/store.rs) | 새 스키마로 재작성한다. App Tools call/caller ID, history ordinal/cursor, 본문 일치 귀속과 기존 상태 전이·마이그레이션을 제거한다. |
| [src/config.rs](src/config.rs), [src/cli.rs](src/cli.rs), [src/main.rs](src/main.rs) | 중앙 운영 경로·schema v3 설정·`init`/`doctor`/`run`으로 재작성한다. `[desktop]`, 실행 파일 옆 설정, 사용자 지정 `data_dir`, 구 `--config`, `--project`, 구 probe 명령을 제거한다. |
| [Cargo.toml](Cargo.toml) | Desktop 설명과 구 `probe` feature를 제거한다. 새 프로세스·WebSocket 클라이언트 의존성을 추가하고 불필요한 의존성은 정리한다. |
| [기존 scripts](scripts/) | Desktop MCP·steer·caller idle/restart 실증 스크립트와 생성 캐시를 삭제한다. 새 구현의 연결 경로로 재사용하지 않는다. |
| [기존 tests/evidence](tests/evidence/), [기존 media fixtures](tests/fixtures/media-8a37f753ee72/) | 구 백엔드 증거·전용 세션 지정·수동 체크리스트·그 전용 fixture를 삭제한다. 새 재현용 fixture는 별도 테스트 구조로 작성한다. |
| [README](README.md), [요구사항](wiki/REQUIREMENT.md), [용어](wiki/TERMS.md), [로그](wiki/LOG.md), [에이전트 지침](AGENTS.md) | 새 계획으로 교체한다. 이전 백엔드의 계획·요구·통과 이력은 기준 커밋에서만 조회한다. 이 문서들의 계획 교체는 이번 턴에 완료했다. |
| [설정 예시](discodex.toml.example) | schema version 3과 필수 `default_project_root`를 기록하고 `%LOCALAPPDATA%\discodex\config.toml` 배치를 설명한다. |

구 백엔드를 선택하는 설정·feature·호환 어댑터를 남기지 않는다. 새 코드가 앱 내부 DB, 앱 번들 MCP, 앱 IPC에 접근하는 경로도 만들지 않는다. 구 버전 운영 상태 DB를 새 DB로 열거나 자동 변환하지 않는다. 실사용 중인 별도 배포 폴더를 수정하는 작업은 이 소스 전환과 구분해 대상 경로·실행 프로세스를 확인한 뒤 수행한다.

### 3.2 살릴 Discord 동작

- Serenity Gateway, bot 인증, `GUILDS`·`GUILD_MESSAGES`·`DIRECT_MESSAGES`·`MESSAGE_CONTENT` intent를 유지한다.
- 서버 채널 ID 허용 목록, DM 사용자 ID 허용 목록, 봇·webhook 입력 제외, interaction 지연 응답을 유지한다.
- 정본 명령 여섯 개와 인자를 유지한다. 현재 애플리케이션의 전역 명령 교체와 허용 서버의 같은 애플리케이션 중복 명령 정리를 재사용한다.
- 메시지 분할, 모든 텍스트 발신의 멘션 비활성화, Discord HTTP 오류·rate limit 처리, 원래 대화로 결과 보내기를 유지한다.
- 첨부 다운로드·캐시 정리와 `/file`의 파일 준비·업로드 중 재사용 가능한 순수 로직을 살린다. 경로와 저장 인터페이스는 새 구조에 맞춘다.
- Discord callback에서는 백엔드 JSON 필드나 전송 프레임을 해석하지 않는다. 새 서비스 계층에 타입이 있는 요청을 전달한다.

## 4. 새 모듈과 경계

```text
Discord Gateway / HTTP
        ↕
discord/                 명령 파싱·허용 목록·메시지 표시·파일 발신
        ↕
bridge/                  대화 선택·세션 소유권·요청 귀속·턴 처리·복구
        ↕                         ↕
app_server/              store/ → %LOCALAPPDATA%\discodex\state.sqlite
        ↕ WebSocket
codex.exe app-server proxy --sock <검증한 소켓>
        ↕ 같은 연결의 바이트 전달
기존 로컬 App Server 데몬
```

| 모듈 | 책임 |
| --- | --- |
| `config`, `cli`, `main` | 중앙 설정·운영 경로, 기본 프로젝트, init/doctor/run 조립 |
| `app_server/discovery` | 네이티브 실행 파일 확인, `daemon version` JSON 파싱, 소켓·버전 확인 |
| `app_server/transport` | proxy 자식 프로세스, WebSocket 접속·ping/pong·close·끊김 통지 |
| `app_server/protocol`, `client` | 사용 메서드의 DTO, RPC pending map, 응답·이벤트·서버 발신 요청 분리 |
| `bridge/router`, `turns`, `recovery` | Discord 요청 직렬화, 세션·턴 귀속, 이벤트 적용, 재연결 시 API로 상태 복원 |
| `discord` | 기존 전송·명령·허용 목록·표시 로직. 백엔드 의존 코드는 서비스 호출로 치환 |
| `store` | SQLite 트랜잭션·중복 방지·outbox·재시작 복구. 비동기 실행기를 막지 않게 DB 작업 수행 |
| `files`, `process_lock` | 중앙 운영 폴더의 첨부·임시 파일, 명시적 파일 발신, 사용자별 단일 실행 잠금 |

처음부터 두 백엔드를 지원하는 추상화는 만들지 않는다. `AppServerClient`와 브릿지 도메인 타입을 새로 작성한다. 테스트에서 전송·Discord HTTP 경계를 대체할 수 있게 실제 I/O의 경계를 분리한다.

Rust 구현은 `tokio::process`와 비동기 I/O를 사용한다. proxy의 stdout/stdin을 읽기·쓰기 스트림으로 묶고 `tokio-tungstenite`와 `futures-util`로 WebSocket을 처리한다. 수동으로 WebSocket masking·fragmentation을 구현하지 않는다. SQLite는 기존 bundled `rusqlite`, Discord는 기존 Serenity를 우선 유지한다.

## 5. App Server 연결과 프로토콜

### 5.1 발견과 연결

1. 설정의 `codex_executable`을 절대 경로의 네이티브 `codex.exe`로 검증한다. `.cmd`·`.ps1`·shell command 문자열은 실행 대상으로 받지 않는다.
2. `codex_executable app-server daemon version`을 실행하고 JSON을 파싱한다. 이 발견용 자식 프로세스에만 설정의 `codex_home`을 `CODEX_HOME`으로 전달한다. 사용자가 환경변수로 브릿지 설정을 공급하게 만들지 않는다.
3. `status=running`, 실행 서버 버전, `socketPath`, 관리 실행 파일 경로를 확인한다. `socket_path`를 명시했다면 발견된 데몬과 같은 대상인지 확인하며, 서로 다르면 접속을 중단한다. 임의 소켓 나열·포트 추측으로 대체하지 않는다.
4. 기본 검증 버전은 `0.169.0`이다. proxy 실행 파일과 서버 버전을 함께 확인한다. 미검증 버전은 호환 실패로 표시하고 서버를 자동 업데이트하지 않는다. 지원 버전 추가는 스키마 비교와 연결·턴·복구 검증을 동반한다.
5. `codex.exe app-server proxy --sock <socketPath>`를 숨김 자식 프로세스로 실행한다. stdout은 전송 바이트 전용, stderr는 제한된 진단 로그로 별도 소비한다.
6. proxy 스트림에서 **HTTP WebSocket Upgrade를 먼저 수행**한다. 공식 클라이언트와 같은 `ws://localhost/` 요청 URI를 사용하되 실제 TCP 연결은 열지 않는다. `Origin`을 임의로 추가하지 않는다.
7. WebSocket text message 하나에 JSON 객체 하나를 보낸다. RPC는 `method`, `params`, `id`를 사용하고 `jsonrpc` 필드는 넣지 않는다. proxy stdin에 JSONL을 직접 쓰지 않는다.
8. `initialize`에 `clientInfo.name=discodex`와 실제 브릿지 버전을 보내고, 성공 응답 뒤 `initialized` notification을 보낸다. 기본 `experimentalApi=false`로 시작한다.
9. 초기 연결·handshake 제한은 각각 10초, 일반 RPC 응답 제한은 30초다. 응답 제한은 작업 실행 시간을 제한하지 않는다. 장기 턴에는 고정 완료 제한을 두지 않는다.

### 5.2 읽기와 쓰기 분리

- reader 하나가 계속 WebSocket을 읽는다. `id`가 있는 응답은 pending RPC에 즉시 전달하고, notification과 서버 발신 요청은 별도 처리 경로로 보낸다. 숫자형·문자열형 ID를 구분해 보존한다.
- writer는 직렬화한다. 요청을 pending map에 등록하고 필요한 DB 기록을 확정한 뒤 전송한다. RPC 응답을 기다리는 mutex가 reader를 막지 않게 한다.
- RPC ID는 연결 세대 안에서 유일하게 만든다. 이전 연결의 늦은 응답을 새 연결의 요청으로 처리하지 않는다.
- 이벤트 처리 큐는 크기를 제한한다. 포화 시 완료·실패 이벤트를 조용히 버리지 않는다. 상태 재동기화가 필요함을 기록하고 연결을 복구한 뒤 공식 이력 API로 보충한다.
- 알 수 없는 notification은 메서드명만 진단하고 무시할 수 있다. 필수 응답 필드가 없거나 잘못된 프레임이면 연결을 실패 처리한다. App Server JSON-RPC 오류 응답은 RPC method·code·분류와 제어 문자를 정리하고 1,024자로 제한한 `error.message`를 중앙 일별 로그에 남긴다. 연결 종료는 서버 거절과 별도 기록한다. 사용자 본문·전체 RPC 프레임·params는 로그에 쓰지 않고 상세 오류를 Discord 응답에 노출하지 않는다.

### 5.3 사용할 API와 이벤트

| 목적 | API / 이벤트 | 처리 지시 |
| --- | --- | --- |
| 연결·계정 확인 | `initialize`, `initialized`, `account/read` | 계정 확인은 `refreshToken=false`. 인증·토큰 갱신 UI를 구현하지 않는다. |
| 세션 목록 | `thread/list` | `cwd`, `archived=false`, 현재 계정, interactive source를 지정한다. cursor를 따라 읽으며 사용자 페이지는 15개씩 표시한다. |
| 소속·상태 확인 | `thread/read` | 전체 이력을 요구하지 않고 프로젝트 cwd와 runtime 상태를 확인한다. |
| 기존 세션 재개 | `thread/resume` | `threadId`, `excludeTurns=true`, 프로젝트 cwd와 세션별 정책을 전달한다. `thread/read`가 `thread not loaded`를 반환하면 프로젝트 한정 `thread/list`로 소속을 확인한 뒤 재개한다. 빈 세션의 `no rollout found`는 첫 `turn/start` 전에 재개를 생략한다. |
| 새 세션·제목 | `thread/start`, `thread/name/set` | 프로젝트 cwd·영속 세션·정책을 지정한다. 세션 ID를 먼저 저장하고 제목 설정과 첫 입력을 분리한다. 세션별 모델 옵션 또는 `app_server.model`을 지정한다. |
| 새 턴 입력 | `turn/start` | `threadId`, `input`, 저장된 `clientUserMessageId`를 전달한다. 세션별 모델/추론 깊이가 봇 전체 설정을 덮고, 봇 전체 설정이 daemon 기본값을 덮는다. |
| 같은 턴 추가 입력 | `turn/steer` | `threadId`, `expectedTurnId`, `input`, `clientUserMessageId`를 전달한다. 응답 `turnId`가 예상 턴과 같은지 확인한다. |
| 진행·답변 | `turn/started`, `item/started`, `item/agentMessage/delta`, `item/completed`, `turn/completed` | `threadId`·`turnId`·item ID로 조합한다. 완료 상태와 답변 본문 확보를 구분한다. |
| 상태 변화·오류 | `thread/status/changed`, `error` | 해당 요청의 상태를 갱신한다. 알림 하나만 보고 성공·실패를 추정하지 않는다. |
| 재연결 보충 | `thread/turns/list`, `thread/items/list` | 페이지를 끝까지 따라 필요한 턴·입력을 조회한다. 앱 DB나 JSONL을 직접 읽지 않는다. |

`thread/list`의 source는 검증 버전의 `cli`·`vscode`·`appServer`를 대상으로 하고 subagent·보관 세션을 제외한다. 서버의 cwd 필터와 별도로 반환된 경로를 정규화해 프로젝트와 정확히 같은지 검사한다. Windows 경로는 extended prefix·대소문자·구분자·junction 해석을 일관되게 처리하며 문자열 접두사만으로 소속을 판정하지 않는다. 최초 50개만 읽는 임의 제한을 두지 않는다.

### 5.4 서버가 보내는 요청

notification과 응답이 필요한 서버 요청을 구분한다. 이번 버전은 structured user-input·MCP elicitation·동적 도구·승인 UI를 광고하지 않는다. 일반 모델 질문은 agentMessage 텍스트로 Discord에 전달한다.

서버 요청을 받아도 reader가 멈추거나 무기한 응답을 기다리게 두지 않는다. 알려진 승인 요청은 해당 스키마의 거절·취소 응답으로 처리하고 원래 대화에 지원 범위를 알린다. 미지원 도구·구조화 질문 요청에는 JSON-RPC 오류를 응답하고 `needs_attention`으로 기록한다. 작업을 임의로 승인하거나 외부 인증 토큰을 만들어 응답하지 않는다. 관리 정책에 따른 필수 승인과 사용자 입력의 정식 지원은 별도 요구 변경으로 다룬다.

## 6. Discord 명령과 요청 처리

| 입력 | 새 동작 |
| --- | --- |
| `/project set` | 권한을 검사하고 절대 경로 모달을 연다. 기존 디렉터리는 정규화해 선택하고, 없는 경로는 비공개 확인 메시지 후 생성한다. 실제 경로가 바뀌면 이 대화의 선택 세션을 비운다. |
| `/project reset` | 이 대화의 프로젝트를 기본 경로로 되돌린다. 실제 경로가 바뀌면 선택 세션을 비운다. |
| `/sessions [page]` | 현재 프로젝트·현재 계정의 비보관 세션을 15개씩 title·preview 중심으로 표시한다. ID는 목록에 표시하지 않는다. |
| `/use` | 모달에서 title·preview로 표시된 세션을 이 대화의 기본값으로 저장한다. 목록 밖 세션은 title·preview로 검색하고, 알고 있는 ID는 보조 입력으로만 받는다. 모델·추론 깊이를 입력하면 세션별 설정도 갱신한다. |
| `/new` | 모달에서 세션 제목·첫 메시지·모델·추론 깊이를 입력한다. 새 세션을 기본값으로 선택한 뒤 첫 턴을 시작한다. 설정은 첫 입력부터 적용한다. |
| `/send` | 모달의 현재 프로젝트 세션 셀렉트에서 title·preview로 대상을 찾고 메시지·모델·추론 깊이를 입력한다. 목록 밖 세션은 title·preview로 검색하고 ID는 보조 입력으로 쓸 수 있다. 기본 선택은 바꾸지 않는다. 활성 턴 steer에는 새 설정이 적용되지 않는다. |
| `/file` | 모달에서 파일 경로를 입력한다. 상대 경로는 프로젝트 기준, 절대 경로는 지정 위치의 파일 하나를 원래 대화에 첨부한다. |
| 일반 메시지·첨부 | 현재 대화에서 선택한 세션으로 입력한다. 선택이 없으면 현재 프로젝트에서 새 세션을 만들고 첫 입력을 보낸다. |
| `/status` | 데몬 연결·버전, 선택 세션과 유효 모델/추론 깊이, 실제 턴, 최근 요청·진행·결과·파일 전달, 복구·확인 필요 상태를 표시한다. |

`/use`와 `/send` 모달의 세션 셀렉트는 현재 대화 프로젝트에서 조회한 비보관 세션 중 최대 25개를 title·preview로 표시한다. 다른 세션은 이름이나 preview 일부를 보조 입력란에 넣어 유일하게 일치할 때 선택한다. ID 직접 입력은 알고 있을 때만 사용하는 보조 경로다. Discord 첨부는 일반 채팅 메시지로 현재 선택 세션에 전달한다. 특정 세션에 첨부하려면 `/use`로 먼저 선택한 뒤 채팅에 첨부한다.

`model`과 `reasoning_effort`는 세션별로 저장한다. 생략하면 기존 세션 값이 유지되고, 값 `default`는 해당 항목을 봇 전체 설정(`app_server.model`, `app_server.reasoning_effort`) 또는 daemon 기본값으로 되돌린다. 추론 깊이 값은 모델이 지원하는 문자열을 사용한다.

서버의 `/project`는 Discord Administrator 권한, DM의 `/project`는 기존 허용 사용자 목록을 요구한다. 없는 경로의 비공개 확인 버튼은 요청 사용자만 누를 수 있고 10분 뒤, 봇 재시작 뒤, 해당 대화 프로젝트가 먼저 바뀐 뒤에는 무효다. 버튼을 누르면 권한·절대 경로·프로젝트 변경 번호를 다시 검사한 후 필요한 상위 폴더까지 만든다. 확인 전에 파일 시스템이나 프로젝트 선택을 바꾸지 않는다. 생성 오류는 프로젝트 선택을 유지하고 이미 생성된 일부 경로를 자동 삭제하지 않는다. 중복 클릭은 한 번만 처리한다.

프로젝트 변경 번호를 `/new`, `/use`, `/send`, `/file`, 프로젝트 확인의 모달·component ID와 연계한다. 제출 순간 버전이 바뀌었으면 거절하고 요청·파일 DB 행을 만들지 않는다. 각 요청과 파일 전송은 접수 당시 정규화한 프로젝트 경로·대화 키·목적지를 기록한다. 프로젝트가 바뀌어도 기존 작업의 세션과 전달 목적지는 유지한다. `/sessions`, `/use`, `/send`는 현재 대화 프로젝트의 세션만 처리한다.

### 6.1 소유권과 동시 입력

- 대화 키는 서버 채널·Discord 스레드·DM을 구별할 수 있게 실제 channel ID와 채널 종류로 구성한다. 요청의 channel·author·선택 세션은 접수 시 저장한다.
- 세션별 입력 판단과 전송을 직렬화한다. 대기 중인 네트워크 RPC 전체에 전역 잠금을 걸어 다른 세션을 막지 않는다.
- 브릿지가 시작한 활성 턴의 소유 대화는 하나다. DM의 추가 입력은 `turn/steer`로 같은 턴에 보낸다. 서버 채널의 일반 입력·첨부와 `/send`는 같은 대화 작업을 접수 순서대로 대기한다. `/new`는 별도 세션을 시작한다.
- 브릿지가 만든 Discord 작업 스레드의 메시지·첨부는 그 스레드에 연결된 세션의 정확한 활성 App Server turn에 steer한다. 채널에서 기본 세션이나 프로젝트가 바뀌어도 기존 작업 스레드의 연결은 유지한다. 턴이 끝난 스레드의 입력은 조용히 무시한다. 입력 접수 뒤 steer 전송 전에 턴이 끝났거나 App Server가 비활성 턴이라고 거절하면 새 턴으로 재시도하거나 대기열에 넣지 않는다.
- 일반 메시지는 접수 즉시 `👋`를 표시하고 턴이 시작되면 진행 반응으로 바꾼다. 대기 중인 요청은 턴이 시작될 때까지 `👋`를 유지한다. `/send` 대기 안내는 비공개로 표시한다. 대기 입력은 접수 당시 프로젝트·세션·목적지·첨부·요청별 모델 설정을 보존한다. 같은 세션을 다른 Discord 대화나 Codex 앱이 점유하면 기존 사용 중 안내를 표시한다.
- 이전 턴의 최종 Discord 조각 전송과 부모 채널 답변 상태 갱신 결과를 기록한 뒤, 세션이 유휴인지 확인하고 대기열 하나를 시작한다. Discord 결과 전달이 실패로 기록돼도 대기열을 이어간다.
- 다른 대화가 소유한 활성 턴에는 입력하지 않는다. 브릿지의 요청 기록 없이 다른 클라이언트가 시작한 활성 턴도 사용 중으로 표시한다. 종료 뒤 새 입력을 받는다.
- DM·일반 세션 입력은 steer 전에 턴이 끝났다는 명확한 거절을 받으면 기존 동작에 따라 상태를 다시 확인하고 같은 요청을 새 `turn/start`로 한 번 처리할 수 있다. 작업 스레드의 exact-turn 입력은 종료를 확인하면 조용히 닫고 새 turn을 만들지 않는다. ACK 유실·연결 종료처럼 접수 여부가 불명확하면 재전송하지 않는다.
- `/new`는 생성 결과를 저장한 뒤 기본 선택과 첫 입력을 진행한다. 생성 ACK만 유실된 경우 자동 재생성하지 않는다. 제목 설정 실패를 첫 입력이나 결과 관찰 실패로 확대하지 않는다.

### 6.2 입력 식별자와 답변 귀속

1. Discord message/interaction ID를 유일 키로 접수하고 브릿지 요청 UUID를 만든다. 이벤트가 중복돼도 UUID와 작업을 새로 만들지 않는다.
2. 이 UUID를 `clientUserMessageId`로 보내기 전에 DB에 저장한다. RPC ID·전송 상태·대상 thread·예상 turn도 저장한다.
3. `turn/start` 응답과 `turn/started`·userMessage 이벤트를 대조한다. `turn/steer`는 응답의 `turnId`와 기존 턴을 대조한다. 이벤트가 ACK보다 먼저 올 수 있으므로 조합이 확정될 때까지 보관한다.
4. 실제 입력 item의 `clientId`와 브릿지 UUID의 대응을 Rust 실제 왕복 관문에서 검증하고, 확인한 실제 item ID·turn ID를 함께 저장한다. prompt 본문 일치로 귀속을 복원하지 않는다.
5. ACK 유실 시 공식 이력 API에서 같은 `clientId`를 찾아 복구한다. 식별자가 누락됐거나 후보가 여럿이면 `uncertain`으로 남기고 자동 답변 전달·재전송을 보류한다.
6. 브릿지 입력이 연결되지 않은 턴의 진행·최종 답변은 Discord에 보내지 않는다. 대화의 기본 선택이 바뀌어도 기존 턴은 접수 때 저장한 목적지로 전달한다.

`clientUserMessageId`는 상관관계 식별자다. 서버가 모든 쓰기를 멱등 처리한다고 가정하지 않는다. `thread.sessionId`, RPC ID, userMessage item ID와 실제 `turn.id`도 서로 대체하지 않는다.

### 6.3 진행과 최종 결과

- 일반 Discord 메시지 요청 상태는 원본 메시지 반응으로 표시한다. 👋는 최초 요청 접수, 👨‍💻는 턴 진행 중 항상 유지, 🧠는 도구 사용 중 👨‍💻에 추가, ✍️는 답변 작성 중 🧠에 추가, ✔는 최종 결과 전달 완료, ⚠️는 실패·중단·확인 필요를 뜻한다. 상태가 바뀌면 현재 집합에서 빠지는 반응을 먼저 삭제한 뒤 새 반응을 추가한다. 대기 요청은 별도 대기 반응 없이 👋를 유지한다.
- 일반 메시지, `/new`, `/send`의 진행 브리핑은 현재 App Server가 보낸 `phase=commentary` 완료 agentMessage에서만 만든다. `turn/start`의 summary는 `none`으로 설정한다. 정확한 `threadId/turnId/itemId`와 item 단계에 연결된 본문 또는 같은 item의 delta만 사용한다. 이벤트 조각은 item 완료까지 모은다. 허용 서버 채널의 첫 commentary는 채널 답변 메시지로 게시하고 그 메시지에서 공개 작업 스레드를 만든 뒤 같은 commentary를 스레드 첫 봇 메시지로 게시한다. 이후 commentary도 각각 순서대로 스레드에 게시한다. DM은 기존 단일 진행 메시지를 갱신한다. commentary가 없으면 최종 답변을 채널 또는 DM에 바로 게시한다. raw reasoning·reasoning summary·plan·도구 인수·실행 결과는 발신하지 않는다.
- SQLite `progress_updates`에 source item/part·대화·목적지·본문·전송 상태와 각 Discord message ID를 append-only로 기록한다. `turn_progress_messages`에는 턴별 부모 답변 message ID와 Discord thread ID·생성 상태를 기록한다. 대화·채널·접수 프로젝트가 모두 일치하고 현재 허용 목록에 있을 때만 발신한다. `pending`만 재연결 뒤 발신할 수 있으며 발신이 시작된 뒤 결과가 모호하면 `uncertain`으로 기록하고 자동 재전송하지 않는다. thread 생성 응답이 유실되면 답변 메시지 ID로 조회해 부모·봇 소유권을 확인한다. 확보할 수 없고 최종 전송이 아직 시작되지 않았다면 원래 채널로 답변한다. 진행·스레드 표는 SQLite schema v5, 최종 첨부 경로를 포함하는 outbox는 schema v6에 저장한다. 설정 schema v3와는 별개다.
- 최종 답변은 DM 진행 메시지에 본문으로 남긴다. 서버 채널에 작업 스레드가 있으면 답변 조각을 원래 채널과 작업 스레드 양쪽에 순서대로 게시하고, 첫 채널 답변 메시지는 첫 답변 조각으로 바꾼다. 스레드가 없으면 원래 채널에 한 번 게시한다. 성공 상태 문구로 최종 답변을 덮어쓰지 않는다. 전송 결과가 불확정이면 중복 발신하지 않는다.
- 최종 결과는 턴의 terminal 상태와 완성된 답변 item을 함께 확보한 뒤 outbox에 넣는다. 검증 기준 버전의 `phase=final_answer`를 순서대로 전달한다. 최종 phase가 없을 때는 terminal 턴의 `partial_answer` 또는 phase가 없는 마지막 agentMessage로 보충하고 이 규칙을 fixture로 고정한다.
- slash/modal 입력에는 반응을 달 원본 메시지가 없다. `/new`, `/send` 성공 접수 확인은 별도로 보내지 않는다. guild 요청은 commentary 작업 스레드와 부모 채널 답변 메시지를 사용하고, DM은 기존 단일 진행 메시지를 갱신한다. 대기 `/send`는 비공개 접수 안내를 유지한다. 오류와 `/status`, `/sessions` 결과는 별도로 안내한다.
- 완료·실패·중단·승인 필요·입력 확인 필요·연결 복구 중을 구분한다. 3시간 뒤에는 장기 작업임을 알리고 관찰을 계속한다.
- 기존 텍스트 분할과 멘션 차단을 재사용한다. 최종 답변의 앞 조각이 실패·불확정이면 뒤 조각만 전송하지 않는다.
- 완료 답변에서 기존 `.md` 파일 경로를 언급하면 접수 당시 프로젝트를 기준으로 경로를 확인하고, guild 작업 스레드가 이미 있을 때만 첫 최종 답변 메시지에 고유 파일 최대 10개를 첨부한다. 부모 채널 답변에는 파일을 붙이지 않고 DM은 무시한다. 첨부 경로는 SQLite outbox에 저장해 재시작 복구 때도 대상을 유지한다. 작업 스레드가 없거나 파일이 존재하지 않으면 자동 첨부하지 않는다.

### 6.4 첨부와 로컬 파일

- 입력 첨부는 `%LOCALAPPDATA%\discodex\attachments/<request_uuid>/`에 UUID 파일명으로 저장하고 원래 이름·MIME·크기·출처를 DB에 기록한다. 다운로드는 Discord API가 제공한 HTTPS 첨부 주소에 한정한다.
- 기존 입력 제한인 파일당 25 MiB, 요청당 50 MiB, 캐시 전체 1 GiB를 유지한다. 다운로드 도중에도 실제 바이트 수로 제한한다.
- 이미지 입력은 검증한 `localImage`와 절대 경로를 사용한다. 그 밖의 파일은 원래 파일명과 로컬 경로를 일반 text input에 명시한다. 구 delegation XML이나 존재하지 않는 범용 file input 타입을 만들지 않는다.
- 실제 파일이 데몬과 같은 사용자 계정에서 읽히는지 검증한다. 첨부 준비 실패는 App Server 입력 전에 확정 실패로 기록한다.
- `/file`은 사용자 명령으로 발신한다. 프로젝트 안으로 경로를 제한하거나 별도 자체 크기 상한을 다시 넣지 않는다. Discord가 반환한 실제 업로드 거절은 실패로 표시한다. 완료 답변에서 언급한 기존 Markdown 파일만 guild 작업 스레드에 자동 첨부하며, 일반 파일이나 DM에는 이 자동 동작을 적용하지 않는다.
- 완료·확정 실패 요청의 입력 캐시는 30일 뒤 정리한다. 실행·복구·불확정 요청이 참조하는 파일은 보존한다. symlink·junction을 따라 다른 디렉터리를 청소하지 않는다.

## 7. 영속 상태와 장애 복구

### 7.1 새 SQLite 구조

`%LOCALAPPDATA%\discodex\state.sqlite`를 새 스키마로 만든다. WAL·foreign keys·busy timeout을 적용하고 사용자 요청과 외부 발신 경계는 트랜잭션으로 기록한다.

| 테이블 | 최소 내용과 유일성 |
| --- | --- |
| `meta` | DB schema version, 정규화한 기본 프로젝트 루트, 설정한 backend 식별자 |
| `conversation_projects` | Discord 대화 키 → 정규화한 프로젝트 경로·프로젝트 변경 번호 |
| `conversation_sessions` | 대화 키 → backend/thread ID. 대화 키 유일 |
| `thread_preferences` | 세션별 모델·추론 깊이 override. 명령의 `default` 선택과 상속 상태를 구분 |
| `requests` | 요청 UUID, Discord 이벤트 유일 키, 대화 키·접수 프로젝트 경로/변경 번호, 부모 목적지와 실제 입력 channel/author, 입력 종류, thread/turn/item/client ID, 대기 순번·요청별 preference patch, 처리 상태·오류·시각 |
| `rpc_commands` | 요청 UUID, 연결 세대·RPC ID, method, 전송 상태, 응답 식별자. 전송 직전 기록 |
| `turns` | backend/thread/turn 유일 키, 소유 대화, 실제 상태, 답변 확보·최종 전달 상태 |
| `progress_updates` | thread/turn/source item/part 순번, 대화·Discord 목적지, 사용자 표시 본문·중복 키·발신 상태·message ID·발송 channel |
| `turn_progress_messages` | 턴별 부모 답변 message ID, Discord thread ID·생성 상태, 최신 commentary, 생성·최종 상태 |
| `items` | backend/thread/turn/item 유일 키, type·phase·확정 본문·처리 위치. 재연결 중복 이벤트 방지 |
| `request_attachments` | 요청 UUID, 원래 이름·캐시 경로·MIME·크기·보존 상태 |
| `delivery_outbox` | 결과 그룹·조각 순서·출처 item·목적지·발송 channel·본문·발신 상태·Discord message ID. 그룹/순서 유일 |
| `file_deliveries` | `/file` interaction 유일 키, 대화 키·접수 프로젝트 경로/변경 번호, 절대 원래 경로·목적지·발신 상태·Discord message ID |
| `runtime_events` | 연결 세대·버전 변화·복구 이력 등 최소 진단 메타데이터. 토큰·전체 RPC 원문 제외 |

backend 식별자는 설정한 daemon home과 정규화한 제어 소켓에 묶는다. 설정을 다른 데몬으로 바꿨을 때 이전 세션 선택·요청을 새 대상으로 자동 적용하지 않는다. 연결 세대는 재접속할 때 새로 만들되 backend 식별자는 유지한다.

### 7.2 상태 전이

| 단계 | 상태와 장애 시 처리 |
| --- | --- |
| 접수·첨부 준비 | `received → preparing → prepared`. 중복 입력은 기존 행을 반환한다. 준비 중 재시작은 입력 전 실패로 처리한다. |
| 외부 입력 경계 | 전송 전 DB 기록 완료 후 `sending`. ACK·실제 입력 확인 후 `accepted/running`. 쓰기 시작 뒤 결과가 모호하면 `uncertain`. |
| 턴 진행 | 실제 이벤트에 따라 `running → completed/failed/interrupted/needs_attention`. 종료 상태와 결과 전달 상태는 별개로 저장한다. |
| 채널 대기열 | `queued → queue_preparing → sending`. App Server 입력 전 재시작은 다시 `queued`; 입력 전송이 시작된 이후 불확정은 `uncertain`이며 자동 재전송하지 않는다. |
| Discord 발신 | `pending → sending → delivered`. 확정 4xx·로컬 준비 오류는 `failed`, ACK 유실·통신 단절·모호한 서버 오류는 `uncertain`. outbox는 원래 목적지와 게시 channel을 각각 고정한다. |
| 진행 업데이트 발신 | `pending → sending → delivered`. guild 첫 commentary는 채널 답변 메시지를 만들고 작업 스레드를 열며, 각 commentary는 스레드에 순서대로 게시한다. 재시작 시 이미 `sending`이던 생성·게시·수정은 `uncertain`으로 바꿔 재시도하지 않는다. pending만 저장된 원래 목적지·허용 목록·턴 소유권을 확인한 뒤 발신한다. |

미완료 요청의 `thread/read`가 `thread not loaded`로 거절되면 같은 프로젝트의 `thread/list`에서 세션을 확인한다. 빈 rollout에서 이미 접수됐을 수 있는 입력이나 이력에서 `clientUserMessageId`를 찾지 못한 입력은 `needs_attention`으로 남기고 자동 재전송하지 않는다. 일시적인 API 오류는 요청 상태를 바꾸지 않는다.

DB 저장 실패 시 외부 쓰기를 시작하지 않는다. App Server가 접수한 뒤 저장에 실패하면 해당 세션의 새 전송을 막고 원래 대화에 한 번 알린 뒤 저장·이력 동기화를 재시도한다. 저장 오류 때문에 같은 입력이나 파일을 다시 보내지 않는다.

### 7.3 재연결과 재시작

1. 소켓·proxy·WebSocket이 끊기면 pending RPC를 해제하고 연결 복구 상태를 저장한다. 전송 가능성이 있는 요청은 `uncertain`으로 전환한다.
2. 복구 중 새 작업 입력은 연결 상태 안내와 함께 거절한다. 영속 대기열에 이미 접수된 요청은 복구가 완료된 후에만 처리한다. `/status`와 로컬 상태 확인은 계속 제공한다.
3. 1·2·4·8·15·30초 backoff와 작은 jitter로 재접속한다. 한 번에 reconnect 작업 하나만 실행한다.
4. 데몬의 현재 버전·소켓을 다시 발견하고 WebSocket·RPC handshake를 새로 한다. 버전이 바뀌면 호환 검사를 먼저 수행한다.
5. 현재 허용 목록·프로젝트·backend를 재확인한 뒤 미완료 요청이 있는 세션만 API로 재개·조회한다. `thread/read`에서 세션이 메모리에 적재되지 않았으면 프로젝트 한정 `thread/list`로 소속을 확인한다. 활성 턴과 userMessage `clientId`를 찾아 저장된 요청과 대조한다.
6. 이벤트 공백은 turn/item pagination으로 보충한다. 이미 저장·발신한 item과 outbox 조각을 중복 처리하지 않는다. 재개 가능한 세션 이력에서 입력 ID를 찾지 못하거나 rollout이 없는 불확정 요청은 `needs_attention`으로 남기며 자동 재전송하지 않는다.
7. 미시작 outbox는 목적지가 여전히 허용된 경우 순서대로 발신한다. 시작한 발신의 결과가 모호한 항목은 `/status`에 확인 필요로 남기며 자동 재발신하지 않는다.
8. 소유권은 영속 미완료 턴에서 복원한다. 재시작 뒤 기본 세션이나 현재 채널 선택으로 기존 요청의 목적지를 다시 정하지 않는다.
9. `progress_updates`, 작업 스레드 연결, 최종 outbox를 각각 복구한다. 정확한 source item/part의 이미 게시된 commentary는 다시 적용하지 않는다. Discord 스레드가 불확정이면 부모 답변 message ID로 조회해 안전한 연결만 복구한다. `clientUserMessageId`와 실제 item/turn을 대조해 입력이 이미 시작됐는지 확인하며 불확정 입력·게시를 다시 보내지 않는다.
10. 재시작 시 `queue_preparing` 요청은 App Server 입력이 시작되지 않은 상태로 `queued`에 복구한다. 현재 대화의 프로젝트 변경이나 선택 세션이 아니라 요청 접수 시 저장된 프로젝트·세션·목적지·첨부·설정으로 이어간다. 앞 턴의 결과 전송 및 부모 상태 기록 후 세션 유휴를 확인해 대기 요청 한 건을 시작한다.

브릿지 종료 시 새 callback 진입을 막고 Gateway를 닫은 뒤 이미 시작한 callback·DB·outbox 작업을 최대 20초 정리한다. WebSocket close 후 브릿지가 만든 proxy 프로세스만 종료·회수한다. 공유 데몬에는 중단·종료 명령을 보내지 않는다. 연결이 사라져도 데몬의 기존 턴이 계속되는지는 관문에서 실제 확인하고, 재접속 시 완료·실패 상태를 API로 복구한다.

## 8. 중앙 설정과 운영 데이터

### 8.1 저장 루트

Windows 운영 루트는 현재 사용자의 `%LOCALAPPDATA%\discodex`다. 비 Windows 개발 환경에서는 OS의 사용자 데이터 디렉터리를 쓴다.

```text
%LOCALAPPDATA%\discodex\
  config.toml                  중앙 설정과 Discord 자격 증명
  state.sqlite                 대화별 프로젝트·세션, 요청·턴·outbox·파일 이력
  state.sqlite-wal, -shm        SQLite 부속 파일
  logs/                        bridge와 proxy의 정제한 진단 로그
  attachments/<request_uuid>/  입력 첨부 캐시
  tmp/                         원자적 저장·다운로드 준비용 파일
  protocol/<server_version>/   로컬 생성 스키마와 버전 메타데이터
  evidence/<run_id>/           합성 시험·진단 결과
```

- 설정·DB·로그·캐시·진단·복구 자료는 모두 중앙 운영 루트에 쓴다. 실행 위치나 프로젝트 경로에 따라 다른 운영 DB를 만들지 않는다.
- 설정은 schema version 3이다. 필수 `default_project_root`는 존재하는 절대 프로젝트 경로다. 모델과 추론 깊이 기본값은 `app_server.model`·`app_server.reasoning_effort`로 설정하며 모든 프로젝트에 적용한다. 세션별 값이 우선한다.
- 각 Discord conversation에는 프로젝트 경로, 선택 세션, 프로젝트 변경 번호를 저장한다. 설정 변경은 대화 하나에만 적용한다. 실제 프로젝트가 바뀌면 해당 대화의 선택 세션을 지운다.
- 요청과 파일 전달은 접수 시점의 프로젝트 경로·프로젝트 변경 번호·목적지를 저장한다. 나중에 프로젝트가 바뀌어도 진행 중 작업과 전달 경로를 다시 지정하지 않는다.
- **공유 데몬이 이미 소유한 인증·세션·이력·패키지·관리 로그는 데몬의 기존 저장소를 사용한다.** 브릿지가 이를 이동·복제하거나 내부 DB·JSONL로 관찰하지 않는다.
- 기존 프로젝트의 `.discodex`는 그대로 보존하며 새 중앙 DB로 복사·마이그레이션하지 않는다. 결정적 fixture는 소스와 함께 관리하고 실제 운영 증거·생성 스키마는 중앙 운영 루트에 둔다.
- 토큰·인증 원문은 로그와 증거에 남기지 않는다. Codex 원본 이력의 자동 정리 기능은 구현하지 않는다.

### 8.2 CLI 계약

```powershell
discodex.exe init --default-project-root C:\work\my-project
discodex.exe doctor
discodex.exe run
```

- `init`: `--default-project-root PATH`를 받아 중앙 schema v3 설정을 생성한다. 옵션을 생략하면 절대 경로를 대화형으로 묻는다. 기존 설정을 덮어쓰지 않는다. 대상 프로젝트의 `.discodex`를 만들거나 수정하지 않는다.
- `doctor`: 중앙 설정, 기본 프로젝트의 존재 여부, native codex, daemon 버전·socket·WebSocket·RPC 초기화·계정·프로젝트 세션 조회와 Discord GET 검사를 수행한다. 세션 생성·재개·입력·명령 등록·Discord 메시지·DM 생성은 하지 않으며 파일·폴더를 만들거나 보고서를 저장하지 않는다.
- `run`: 중앙 사용자별 단일 실행 잠금을 획득하고 DB 복구·데몬 연결·Discord 시작을 조립한다. 실행 디렉터리에서 설정·프로젝트를 추론하지 않는다. 데몬 연결 실패 상태에서도 Discord의 `/status`와 오류 안내를 제공하며 새 Codex 작업은 접수하지 않는다.
- `--project`, `--config`, 사용자 지정 `data_dir` 옵션은 제공하지 않는다. 실행 파일 위치·현재 디렉터리·대상 프로젝트의 기존 `.discodex`는 중앙 데이터 경로에 영향을 주지 않는다.

### 8.3 설정 예시

실제 파일은 `%LOCALAPPDATA%\discodex\config.toml`이다. [설정 예시](discodex.toml.example)를 사용한다.

```toml
schema_version = 3
default_project_root = 'C:\work\my-project'

[discord]
token = ''
allowed_channel_ids = []
allowed_dm_user_ids = []

[app_server]
codex_executable = 'C:\Users\user\.codex\packages\app-server-daemon\current\bin\codex.exe'
codex_home = 'C:\Users\user\.codex'
# 비우면 daemon version이 보고한 socketPath를 사용한다.
socket_path = ''
# 비우면 데몬의 기본 모델을 사용한다.
model = ''
# 비우면 모델/데몬 기본 추론 깊이를 사용한다. 값은 선택 모델의 지원 값이어야 한다.
reasoning_effort = ''
connect_timeout_seconds = 10
request_timeout_seconds = 30

[behavior]
shutdown_drain_seconds = 20
```

`default_project_root`는 필수 절대 경로다. 설정의 상대 executable/home/socket 경로는 중앙 운영 루트 기준으로 해석한다. `data_dir`·사용자 지정 상태 디렉터리·옛 `[desktop]` 설정을 받지 않는다. 알 수 없는 키와 지원하지 않는 schema version은 명시적으로 거절한다. Full Access 정책은 1절의 현재 제품 동작으로 고정하고 사용자에게 다른 설정 조합을 요구하지 않는다.

## 9. 구현 순서와 단계별 통과 기준

순서를 지킨다. 각 단계의 검증은 새 코드로 수행하며 실제 전송 시험은 사용자가 지정·허용한 전용 테스트 세션과 Discord 채널/DM에서 합성 입력만 사용한다. 현재 사용 중인 다른 대화를 시험용으로 선택하지 않는다.

### A. 기존 백엔드 제거와 새 골격

 - [ ] 3절 목록에 따라 구 코드·probe feature·스크립트·증거·전용 fixture를 삭제한다. 구 스크립트·문자 fixture와 기존 증거는 제거했으나 미디어 PNG 1개가 남아 있다.
- [x] Discord 전송부를 분리하고 새 bridge 도메인 요청/결과 타입으로 연결한다. 미구현 경로를 성공으로 응답하지 않는다.
- [x] CLI·설정·진입점·사용자 단일 실행 잠금을 새 구조로 바꾸고 중앙 운영 루트를 사용한다.
- 통과: 새 골격이 빌드되며 실행 코드의 App Tools·caller 문맥·직접 history DB 참조가 0건이다. 구 기능 선택 스위치가 없다.

### B. 설정·영속 저장과 Discord 순수 기능

- [x] 새 DB의 초기 접수 기록·Discord 이벤트 중복 방지·목적지 고정·outbox 조각 순서/중복의 단위 시험을 작성한다.
- [x] init 설정 생성이 기존 설정을 덮어쓰지 않는지 단위 시험한다.
- [x] 같은 프로젝트 잠금의 중복 취득과 해제 후 재취득을 Windows 단위 검사로 확인한다.
- [x] `%LOCALAPPDATA%\discodex` 중앙 설정·운영 루트와 schema v3 필수 절대 기본 프로젝트 경로를 구현한다. Windows 경로 alias를 판별한다.
- [x] 만료 첨부 정리에서 캐시 루트 밖 파일을 건드리지 않는지 단위 검사한다.
- [x] mock HTTP의 Discord 401 응답에서도 token을 오류에 노출하지 않는지 검사한다.
- [x] 다른 cwd에서 `init`을 실행해도 중앙 설정 경로가 같고 기존 프로젝트 `.discodex`를 만들지 않는지 검사한다. Windows junction을 cache root로 거부하는지도 검사한다.
- [x] 명령 여섯 개·허용 목록·Unicode 분할·멘션 차단 기본값·파일 준비를 순수 단위 검사한다.
- [x] 대체 HTTP 경계에서 doctor GET 인증 실패와 오류 token 비노출을 검사한다.
- [x] Serenity mock HTTP proxy에서 명령 등록 경로·payload와 401 오류·token 비노출을 검사한다. Gateway ready handler는 등록 실패를 로그로 남긴다.
- [x] 선택 설정 `app_server.reasoning_effort`와 `/new`, `/use`, `/send` 세션별 `model`·`reasoning_effort` 옵션을 추가했다. 세션 override → 봇 전체 설정 → daemon 기본값 순으로 적용하고, `default`는 봇 설정/daemon 기본값으로 되돌린다. 활성 턴의 steer는 현재 턴 설정을 유지한다.
- 통과: 외부 쓰기 없이 경로·설정·저장·Discord의 기존 사용자 계약이 보존된다.

### C. Rust의 기존 데몬 연결 관문

- [x] Rust에서 네이티브 proxy 실행 → WebSocket Upgrade → initialize/initialized → account/read → 프로젝트 thread/list를 통과한다.
- [x] 실제 CLI·서버 버전과 생성 스키마 hash를 `.discodex/evidence/<run_id>/`에 기록한다.
- [x] 가짜 WebSocket 전송에서 응답보다 앞선 notification, 문자열/숫자 ID의 구분, ping/pong 처리를 확인한다.
- [x] 가짜 WebSocket에서 분할된 text frame을 조립하고 peer close 때 대기 RPC를 끝낸다.
- [x] RPC timeout 때 쓰기 결과가 불확정임을 오류에 표시한다.
- [x] 실제 proxy process 종료에서 stdout EOF가 WebSocket을 닫고 공유 daemon이 계속 실행 중임을 확인한다. 재접속 뒤 account/read와 thread/list도 통과했다. 기록: [.discodex/evidence/54a9ee3b-31e7-4ec9-8191-016f6b98924c/proxy-eof.json](.discodex/evidence/54a9ee3b-31e7-4ec9-8191-016f6b98924c/proxy-eof.json).
- [x] 대체 stderr pipe를 끝까지 drain하고, fake peer 응답 부재에서 WebSocket handshake timeout이 반환됨을 확인한다.
- [x] 대체 proxy process가 stderr를 내고 handshake 전에 종료할 때 실패로 처리하는지 확인한다.
- [x] 브릿지 연결을 닫아도 기존 공유 데몬이 종료되지 않음을 확인한다. daemon lifecycle 명령을 호출하지 않았음을 확인한다.
- 통과: Rust가 Desktop 앱·Node·Python 없이 실행 중인 데몬과 연결한다. 현재 계획 작성 중의 조사 스크립트 성공으로 대신하지 않는다.

### D. 세션·턴·귀속 관문

- [x] 전용 세션에서 thread/start, 첫 turn/start, 맥락 유지 후속 turn, 실제 in-progress turn/steer를 확인한다. 합성 검증 세션은 `01a1e46d-01f1-7160-b24f-3686f26f4d20`이다.
- [x] 실제 App Server와 BridgeService/SQLite에서 `clientUserMessageId → userMessage.clientId → item ID → 실제 turn ID` 연결을 확인한다. 기록: [.discodex/evidence/0ac1eba3-0a8e-4c90-9474-194b36cc4cd5/live-session.json](.discodex/evidence/0ac1eba3-0a8e-4c90-9474-194b36cc4cd5/live-session.json), [.discodex/evidence/d09fbd76-7863-456b-b314-7f6d48d55b8c/live-bridge.json](.discodex/evidence/d09fbd76-7863-456b-b314-7f6d48d55b8c/live-bridge.json).
- [x] 동일 본문 두 입력도 서로 다른 `clientUserMessageId`로 구별한다(SQLite 회귀 검사).
- [x] SQLite에서 완료 이벤트가 RPC ACK보다 먼저 기록된 뒤 늦은 turn binding이 terminal 상태를 보존한다.
- [x] 실제 App Server WebSocket 수신 순번으로 `turn/start` ACK와 `turn/started`, `turn/steer` ACK와 연결된 user item 알림의 도착 순서를 기록한다. 두 경우 모두 ACK가 notification보다 먼저 왔고, steer가 같은 turn ID를 유지했다. [증거](.discodex/evidence/ddbfa70d-4d02-4876-9a0a-364f5ec839ed/live-ack-event-order.json)
- [x] 실제 App Server에서 활성 turn 종료 직후의 `turn/steer` 거절을 받아 상태를 재확인하고 `turn/start`를 한 번만 실행한다. 합성 입력의 `clientUserMessageId → item ID → turn ID`와 완료 답변 저장도 확인했다. 허용되지 않은 시험 목적지의 Discord 발신은 차단됐다. [증거](.discodex/evidence/6d6ace7e-4172-4470-a6a2-568e8bf58426/live-steer-end-race.json)
- [x] fake protocol 회귀 검사에서 생성 뒤 첫 입력 거절 시 세션 선택을 보존하고, turn 종료 시점의 steer 거절 뒤 새 turn을 한 번만 시작하는지 확인한다.
- [x] 기본 세션 변경 뒤에도 진행 중인 요청의 대화·채널·작성자·turn 소유 정보가 유지된다(SQLite 회귀 검사).
- [x] BridgeService가 다른 Discord 대화의 사용 중 turn steer를 차단하는지 fake protocol 회귀 검사로 확인한다.
- 통과: 본문 검색이나 앱 DB 없이 입력·턴·목적지를 정확히 연결한다. steer는 같은 실제 turn ID로 확인한다.

### E. Discord 왕복과 파일

- [x] 기존 Discord Gateway에서 전역 명령 여섯 개를 등록하고 지정 guild 채널에서 실제 왕복했다.
- [x] 허용 guild channel에서 `/new`를 실제 왕복해 `clientUserMessageId → item ID → turn ID`, delivered outbox와 Discord response message ID를 대조했다. [증거](.discodex/evidence/7f5c8563-c7b6-4d9d-956f-bd99db2baace/discord-new-roundtrip.json)
- [x] 새 세션을 `/use`로 선택한 뒤 일반 메시지 `DISCODEX-USE-7392`가 완료됐다. request UUID, user item, 실제 turn ID, delivered outbox와 Discord message ID를 대조했다. [증거](.discodex/evidence/f312d206-e94e-4893-a9d6-622583bad751/discord-attachments-roundtrip.json)
- [x] 합성 TXT·PNG를 `/send`에 첨부했다. 두 요청의 입력 item·turn·파일 이름/형식·응답 marker와 delivered Discord message ID를 확인했다. 당시 진행 메시지는 상태 반응 전 변경의 증거이며, 현재 상태 반응 전환의 Discord 왕복은 아직 확인하지 않았다. 같은 증거에 기록했다.
- [x] `/file`의 합성 TXT 첨부가 Discord에 보인 것을 사용자 제공 화면에서 확인했다. 그러나 전송 뒤 DB의 `delivered` 기록에서 `database is locked`가 발생해 재시작 후 상태는 `uncertain`이다. 자동 재전송은 하지 않았고, 오류 표시 및 SQLite WAL 경합을 수정했다. 같은 증거에 상관관계를 기록했다.
- [ ] 사용자는 `/status`, `/sessions` 및 DM 시험도 실행했다고 보고했다. slash 응답은 요청 DB에 저장되지 않고 허용 DM의 일반 메시지 요청은 로컬 기록에서 찾지 못해 완료 증거가 없다. 이 항목은 사용자 검토가 필요하다.
- [ ] 여러 조각 답변과 실제 Gateway의 미허용 사용자·봇·webhook·멘션 필터 왕복은 별도 확인하지 않았다. 순수 허용 목록·멘션 차단은 단위 검사로 통과했다.
- [ ] API 페이지 경계를 넘어선 실제 프로젝트 세션 페이지 조회는 수행하지 않았다. 다른 프로젝트·계정·subagent 제외는 API/경로 단위 검사 범위로 확인했다.
- 통과: 기존 Discord 사용자 동작이 새 백엔드에서 작동하며 raw daemon 이벤트나 다른 작업의 답변이 노출되지 않는다.

### F. 단절·재시작·중복 방지

- [x] SQLite 단위 시험에서 미전송·입력 불확정·Discord outbox/파일 전송 중 상태의 재시작 분류와 자동 재전송 방지를 확인한다.
- [x] RPC 의도를 SQLite에 기록하지 못하게 주입하면 App Server write 경계가 호출되지 않는다.
- [x] fake WebSocket에서 `turn/start` write 뒤 ACK 유실, 서버 accepted 응답 뒤 SQLite turn binding 실패를 주입해 둘 다 `uncertain`으로 남고 재시도되지 않음을 확인한다. RPC 의도를 write 전에 저장하는 실패도 이미 검사했다.
- [x] bridge-owned proxy 종료 중 공유 daemon이 계속 실행됨을 확인한다. 증거는 C 관문 proxy EOF 기록이다.
- [x] proxy 종료 후 재접속해 account/read와 프로젝트 세션 목록 조회를 통과한다. [증거](.discodex/evidence/54a9ee3b-31e7-4ec9-8191-016f6b98924c/proxy-eof.json)
- [x] 실제 활성 turn 진행 중 proxy 연결을 닫고 재접속한 뒤 turn 상태와 완료 결과를 회수한다. [증거](.discodex/evidence/17ce2c30-bf7a-4796-98be-a9ab6877ee34/active-turn-reconnect.json)
- [x] BridgeService 재생성 후 완료된 turn을 App Server에서 복구해 원래 허용 목적지의 outbox로 보낸다. local Discord mock의 HTTP 500 이후 `uncertain`으로 남고 재전송하지 않는다. [증거](.discodex/evidence/1b1e15c4-55ab-4ca4-8a65-4cf8631e3c14/bridge-restart-recovery.json)
- [x] `daemon version` fixture의 `stopped` 상태와 미지원 버전 응답을 발견 단계에서 거부한다.
- [x] outbox 전송 직전 허용 목록에서 빠진 목적지는 외부 요청 없이 `failed` 처리한다(local proxy 검사).
- [x] codex 실행 파일 부재, daemon version의 stopped 응답, 새 세션 생성 ACK 유실을 fixture·fake WebSocket에서 확인한다. 공유 데몬의 실제 재시작은 별도로 허용된 시험에서만 수행한다.
- [x] local Discord HTTP 200 뒤 SQLite `delivered` ACK 저장을 실패시킨다. 재시작 분류는 `uncertain`이고 재전송 대상이 없다. [회귀 검사](src/bridge.rs)
- [x] 같은 Discord event key 중복 접수는 원래 요청을 반환하고 입력을 재실행하지 않는다(SQLite 회귀 검사).
- [x] 두 조각 답변의 첫 HTTP 4xx 실패가 뒤 조각 전송을 막고 전체를 `failed`로 남기는 것을 확인한다(local HTTP mock).
- [ ] 실제 Discord 계정에서 메시지를 보낸 뒤 통제된 장애를 주입하는 왕복 검증은 수행하지 않았다. 대신 실제 `/file` 전송 뒤 SQLite 전달 ACK 저장에서 `database is locked`가 발생했다. 사용자 제공 화면에는 첨부가 보였고 자동 재전송은 없었으며, 재시작 분류는 `uncertain`이었다. 이는 예기치 않은 저장 실패 관찰이며 통제된 주입 관문은 미완료다.
- 통과: 불확정 입력·생성·파일 발신을 자동 반복하지 않는다. 기록된 목적지·소유권·결과 순서를 복구하고 `/status`에 확인 필요 상태를 표시한다.

### G. 마무리와 배포 후보

- [x] `cargo fmt --check`, `cargo test --locked --target x86_64-pc-windows-msvc`(48개 통과, live test 8개는 기본 실행에서 제외, CLI 통합 검사 1개 통과), `cargo clippy --locked --all-targets --target x86_64-pc-windows-msvc -- -D warnings`를 핵심 브릿지 구현 기준으로 통과했다. 추론 깊이 설정 추가 후에는 `cargo check`, release build, doctor를 통과했고 전체 suite는 반복하지 않았다. 유의미한 경계·장애 시험을 유지하고 같은 검사만 불필요하게 반복하지 않는다.
- [x] `cargo build --release --locked --target x86_64-pc-windows-msvc`로 후보를 빌드했다.
- [x] 후보 doctor의 Discord GET 검사까지 통과한다. 지정된 guild channel 권한과 DM 사용자 구성을 확인했다. [doctor 증거](.discodex/evidence/e6c2c390-bcab-4026-b413-5c53e4c279b1/doctor.json)
- [x] 실행 중인 운영 바이너리를 덮어쓰지 않고 후보 실행 파일·SHA-256과 검증한 codex/server 버전을 증거에 기록한다. 최신 doctor run은 `e6c2c390-bcab-4026-b413-5c53e4c279b1`, App Server `0.169.0`, 후보 SHA-256 `342298b9b9b85655eec0c3ae58475148a5f19873eadb2bae0c51c9aa140f9803`이다. App Server와 Discord GET 검사가 통과했다.
- [x] README·설정 예시·요구사항·용어·로그의 구현/미검증 상태를 실제 결과에 맞춰 갱신한다.
- [x] 진행 메시지 기능을 추가했다. Windows 검사 54개 통과, live 전용 검사 8개 기본 제외, CLI 통합 검사 1개 통과. `cargo fmt --all -- --check`, Windows `cargo check`, Clippy, `cargo build --profile fast-release --locked --target x86_64-pc-windows-msvc`가 통과했다. fast-release 바이너리로 PID `8356`을 교체해 PID `15440`으로 실행 중이며 시작 로그에서 Discord Gateway·전역 명령 6개·기존 App Server 연결을 확인했다. SHA-256은 `535A7B4A0F36EF6CE96B8234E18537A2AEE71AA217DC817B7D52DD4A898D8A20`이다. [교체 증거](.discodex/evidence/5fe45bc5-8a61-4316-9b79-9f15c49857cb/bridge-progress-rollout.json)
- [x] 새 진행 메시지의 실제 Discord 왕복을 지정된 전용 DM에서 확인했다. `/new` 요청의 진행 메시지와 최종 marker 답변이 도착했다. [실제 왕복 증거](%LOCALAPPDATA%/discodex/evidence/1d686125-ea0a-4d75-8ece-e8fe16056f36/discord-live-test.json)
- 통과: 아래 완료 기준을 모두 만족한다. 기존 Desktop 증거나 이전 release 성공을 새 배포 후보의 통과로 표시하지 않는다.

### H. 대화별 프로젝트·세션 지정

- [x] Windows 운영 데이터를 `%LOCALAPPDATA%\discodex`로 고정하고 schema v3에 필수 절대 `default_project_root`를 추가한다. `init`, `doctor`, `run`에서 cwd·`--project` 의존성을 제거한다. 기존 프로젝트 `.discodex`는 변경하거나 복사하지 않는다.
- [x] SQLite에 대화별 프로젝트 경로·선택 세션·프로젝트 변경 번호를 저장한다. 실제 프로젝트 변경은 해당 대화의 선택 세션을 지운다. 요청·파일 기록은 접수 당시의 프로젝트·변경 번호·목적지를 보존한다.
- [x] `/project set`·`reset`을 추가한다. guild Administrator/DM 허용 사용자 권한을 확인하고, 없는 디렉터리는 사용자 전용 비공개 10분 확인 후 생성한다. 확인은 프로세스 메모리에만 보관해 재시작 뒤 무효로 한다. 재검사·중복 클릭 방지·CAS 프로젝트 변경과 생성 실패 선택 유지 동작을 넣는다.
- [x] `/sessions`, `/use`, `/send`를 대화의 현재 프로젝트로 제한한다. `/new`, `/file`, 프로젝트 확인 전에 열린 모달·component는 변경 번호가 다르면 거절한다. 모델·추론 깊이 기본값을 봇 전체 설정으로 둔다.
- [x] 폴더 확인 취소·만료·재시작 무효·권한 없는 클릭·중복·중첩 생성·생성 실패, 프로젝트 전환 경합과 기존 선택 유지, 두 대화 간 프로젝트/세션 격리, 프로젝트별 세션 목록 필터, 요청·파일 원래 프로젝트 귀속·재시작 복구를 테스트한다. doctor는 읽기 전용으로 실행해 경로 생성 없이 통과했다.
- [x] Windows 전체 검사와 fast-release 빌드를 완료한다. 64개 단위 검사와 CLI 통합 검사 1개가 통과하고 live 전용 8개는 기본 제외다. fmt·check·Clippy도 통과한다.
- [x] 중앙 설정 doctor와 run을 확인한다. 이전 PID `15440`만 중지하고 새 PID `6912`를 시작했다. 시작 로그에서 Discord Gateway·전역 명령 7개·기존 App Server 연결을 확인했다. daemon은 중단하지 않았다.
- [x] 사용자가 지정한 Discord DM에서 합성 입력·파일 왕복을 확인했다. `/new` 요청은 완료됐고, `/file` 전달은 `delivered`로 저장됐으며 실제 DM 첨부를 확인했다. [실제 왕복 증거](%LOCALAPPDATA%/discodex/evidence/1d686125-ea0a-4d75-8ece-e8fe16056f36/discord-live-test.json)
- 통과: 자동 검사·빌드와 중앙 설정 doctor/run이 성공한다. 실제 Discord 왕복은 지정된 테스트 대화만 사용한다.

### I. Discord 작업 스레드와 요청 대기열

- [x] SQLite schema v5에 턴별 부모 답변 메시지·Discord 작업 스레드 연결, 실제 입력 channel, 대기 순번과 요청별 `/send` preference를 저장한다. schema v6은 작업 스레드 최종 답변의 Markdown 첨부 경로를 outbox에 저장한다. 기존 턴은 `legacy` 표시 방식으로 마무리하고, 이미 발신을 시작한 쓰기는 자동 재전송하지 않는다.
- [x] 허용 guild 텍스트·공지 채널에서 첫 완료 commentary로 부모 답변 메시지를 만들고 공개 스레드를 연다. 스레드 제목은 첫 commentary를 줄여 사용하고 보관 시점은 Discord 기본값을 따른다. 동일 commentary와 이후 commentary를 스레드에 순서대로 게시한다. 작업 스레드가 있으면 최종 답변 전체를 부모 채널과 스레드 양쪽에 게시하며, 첫 부모 답변 메시지는 최종 답변 첫 조각으로 바꾼다. commentary가 없거나 스레드 생성/확보에 실패하면 원래 채널에 한 번 답한다. DM 최종 답변은 DM 메시지 본문에 남긴다.
- [x] 작업 스레드의 메시지·첨부를 저장된 세션과 정확한 활성 turn에 연결한다. 종료 스레드와 종료 직전 steer 거절은 조용히 끝내고 새 turn이나 대기 요청을 만들지 않는다. 부모 채널의 현재 프로젝트·세션 변경과 무관하게 연결을 보존한다.
- [x] 같은 대화의 실행 중 요청 동안 서버 일반 메시지·첨부와 `/send`를 순서대로 대기시킨다. DM은 기존 추가 입력 steer와 단일 메시지 갱신을 유지한다. 다른 대화/Codex 앱 소유 세션은 사용 중으로 막고 `/new`는 별도 세션을 연다. 접수 시점 프로젝트·세션·목적지·첨부·설정값은 요청에 고정한다.
- [x] 이전 결과 발신과 부모 상태 편집을 기록하고 App Server에서 세션 유휴를 확인한 뒤 다음 대기 요청 하나를 시작한다. 앞선 Discord 전송 실패도 대기열을 막지 않는다. 재시작 뒤 `queue_preparing`은 아직 보내지 않은 대기로 복구하고 `sending`은 식별자로 대조한다.
- [x] 읽기 전용 doctor가 허용 guild 채널의 텍스트·공지 유형과 보기·보내기·공개 스레드 생성·스레드 메시지 전송 권한을 계산한다. mock 권한 검사는 역할 권한과 봇 channel overwrite를 포함한다.
- [x] mock Discord/App Server 회귀 검사에서 최종 답변의 부모·스레드 동시 게시, Markdown multipart를 스레드에만 첨부, 대기열 시작·실패 진행과 기존 thread 복구 경계를 확인했다. Windows `cargo test --bin discodex`는 88개 통과, live 전용 8개 제외다. `cargo fmt --check`, Windows `cargo check`, Clippy가 통과했다.
- [x] 허용된 `#notification`과 새 `/new` 합성 세션에서 실제 스레드 왕복을 확인했다. 첫 commentary가 부모 답변과 공개 스레드 첫 메시지로 게시되고, 60개 synthetic ID와 최종 marker가 스레드에 전달된 뒤 부모 답변이 완료·스레드 링크 상태로 수정됐다. `/use`로 원래 선택 세션을 복원했다. 동시 live 대기 입력은 수행하지 않았으며 대기 순서·완료 편집 뒤 시작·전달 실패 뒤 진행은 mock Discord/App Server 검사로 확인했다. 이후 DM 최종 본문을 상태 문구가 덮지 않게 하고 guild 최종 답변을 부모와 스레드 양쪽에 보내도록 소스 동작을 조정했다. 해당 조정은 live 왕복 미검증이다.
- [x] 완료 답변에 언급된 기존 Markdown 파일은 접수 당시 프로젝트 기준으로 찾아 guild 작업 스레드에만 첨부한다. 부모 채널·DM은 첨부하지 않으며 경로는 schema v6 outbox에서 복구한다. parser·저장·mock multipart 검사는 통과했다.
- [ ] 자동 Markdown 첨부의 실제 Discord 왕복은 아직 수행하지 않았다. 사용자가 지정한 테스트 세션과 channel/DM이 확인되면 합성 Markdown 파일로 검증한다.

2026-11-18 최신 소스의 Windows fmt·check·Clippy와 전체 binary test(88 passed, live 전용 8개 제외)를 확인했다. `cargo build --profile fast-release --locked --target x86_64-pc-windows-msvc --target-dir target/markdown-attachment-stage-20261118`로 빌드한 바이너리를 정식 경로 `target/x86_64-pc-windows-msvc/fast-release/discodex.exe`에 설치했다. SHA-256은 `38E053BD6361798751D4959D7568C699BABBA20E0AE50B648219BA6A340E68DF`, 실행 PID는 `18764`, 자식 proxy PID는 `10692`다. 이전 바이너리는 `target/bridge-backup-20261118/discodex-before-markdown-attachment.exe`에 보존했다. App Server daemon은 이번 작업에서 변경하지 않았다. mock multipart 검사는 통과했지만 자동 Markdown 첨부의 실제 Discord 왕복은 아직 확인하지 않았다. [배포 증거](%LOCALAPPDATA%/discodex/evidence/markdown-attachment-bridge-rollout-2026-11-18.json)

2026-11-19 첫 로깅 배포는 App Server JSON-RPC 오류 응답의 `error.message`를 최대 1,024자의 정제된 진단 필드로 중앙 로그에 저장하도록 바꿨다. 상세 내용은 Discord 사용자 응답에 넣지 않는다. Windows `cargo check`, `cargo clippy --all-targets -D warnings`, fmt와 fast-release 빌드를 통과했고 binary 테스트는 실행하지 않았다. 후보 doctor의 App Server 0.169.0, 계정·세션 조회, 공유 daemon 생존, Discord GET이 통과했다. 첫 바이너리 SHA-256은 `8E41016AF1F0DF38E66105506F9910877F722D8714CC7F4C2D948CD9A964FD7A`, PID `16072`, proxy PID `4508`이었으며 이후 복구 수정 배포로 대체했다. 시작 로그에서 `no rollout found for thread id`와 첫 user message 전 `thread/turns/list`를 사용할 수 없다는 서버 응답을 확인했다. [초기 배포 증거](%LOCALAPPDATA%/discodex/evidence/rpc-error-logging-rollout-2026-11-19.json)

2026-11-19 후속 수정은 `thread/read`의 `thread not loaded`를 프로젝트 한정 `thread/list`로 확인하고, 빈 세션의 `thread/resume` 거절 뒤 첫 `turn/start`를 진행하도록 했다. 재시작 복구는 세션·입력 ID를 확인할 수 없는 불확정 요청을 `needs_attention`으로 남기며 재전송하지 않는다. 중간 배포가 잘못 `session no longer belongs`로 분류했던 3건은 `uncertain`으로 복구해 새 경로로 재확인했고, 현재 프로젝트 목록에서 찾을 수 없어 `needs_attention`으로 남았다. Windows fmt·check·Clippy와 fast-release 빌드가 통과했고 doctor 검사도 통과했다. binary 테스트 및 실제 Discord 입력 왕복은 하지 않았다. 최종 SHA-256 `0BCCF8DA829E42BD6B57502884D3EF96F1E2FBA36A3454AA14A889B634767BB7`, PID `14096`, proxy PID `7116`으로 실행 중이며 이전 실행 파일은 `target/bridge-backup-20261119/discodex-before-final-rpc-log-fix.exe`에 보관했다. [최종 배포 증거](%LOCALAPPDATA%/discodex/evidence/thread-recovery-fix-rollout-2026-11-19.json)

## 10. 최종 완료 기준

1. 실행 코드·운영 설정·테스트에서 구 Desktop/App Tools 백엔드가 완전히 제거되어 있다.
2. 보존한 Discord 연결부가 로컬의 기존 App Server 데몬을 통해 세션 조회·선택·생성·입력·진행·최종 답변·같은 턴 steer를 제공한다.
3. 브릿지가 공유 데몬의 lifecycle과 전역 인증·저장소를 소유하지 않는다. Rust 브릿지와 네이티브 proxy 경로만 운영에 필요하다.
4. 브릿지 설정·상태·캐시·로그·운영 증거는 `%LOCALAPPDATA%\discodex`에 누적된다. 대화별 프로젝트·세션은 격리되고 요청·파일 목적지는 접수 시점 기준으로 유지된다. 기존 프로젝트 `.discodex`는 보존한다.
5. 실제 식별자에 기반해 입력과 턴을 연결하며 본문·앱 DB·JSONL에 의존하지 않는다. 다른 턴의 결과를 잘못 보내지 않는다.
6. 재연결·재시작·중복 이벤트·저장 실패·발신 결과 불확정을 명시적으로 처리하고 쓰기를 자동 반복하지 않는다.
7. 새 Rust 구현의 통과 근거와 실제 실행 버전이 기록되어 있고, 미검증 항목은 완료와 구분되어 있다.

### 이전 관문 상태 (A–H)

2026-11-18 I 단계 전의 진행 브리핑·세션 검증: 완료된 App Server `phase=commentary` 본문만 정확한 thread/turn/item 귀속으로 사용했고, 당시 Discord에서는 턴별 메시지 하나를 commentary부터 최종 답변·오류·중단까지 수정했다. `src/progress.rs`의 문장 분리와 SQLite `source_part`·행별 메시지 ID는 이후 Discord thread sink에 재사용했다. 당시에는 모든 outbox 행을 한 턴 메시지로 합쳤고 Discord thread 생성·발신은 아직 없었다. 이 동작은 현재 I 단계 요구사항으로 대체됐다.

Windows 자동 검사 75개, live 전용 8개 제외, CLI 통합 1개와 fmt·check·Clippy(-D warnings)·fast-release가 통과했다. fast-release PID `19212`, SHA-256 `147560FDF97E8C52DC5398ED0FF041C8E0E518AC61E4B0C7F92685345D84E1D6`; App Server `0.169.0` read-only doctor 통과. 지정 DM의 sessionless 일반 메시지는 기본 프로젝트에서 새 세션을 만들고 정확한 `clientUserMessageId`·userMessage 귀속으로 완료됐다. 실제 commentary 2개와 최종 marker가 같은 Discord message ID `1572423583744000051`에 기록됐고, 새로고침 후 최종 답변 표시를 확인했다. 기존 composer 초안 중복으로 요청 본문은 깨끗한 단일 marker가 아니어서 입력 본문 시험은 제한된다. 원래 선택 세션은 작업 종료 후 복원했다. SQLite의 `turns.delivery_status=pending`과 finalized progress의 `outcome=running`은 전달 확인과 일치하지 않아 evidence에 기록했다. 이전 선택 세션 R2는 같은 message ID 수정만 확인됐고 commentary row는 없었다. [최신 검증 증거](%LOCALAPPDATA%/discodex/evidence/progress-commentary-2026-11-18/verification.json)

2026-11-18 세션 UI 변경: `/sessions`는 title·preview·상태만 표시하고 ID는 숨긴다. `/use`·`/send` 메뉴는 title을 label, preview를 description으로 사용한다. 목록 밖 세션은 이름/preview의 유일 검색으로 찾고, ID 입력은 보조 경로로 둔다. Windows 전체 검사 78개, CLI 통합 검사 1개, fmt·check·Clippy가 통과했고 live 전용 8개는 기본 제외됐다. fast-release doctor의 App Server·Discord GET 확인 후 PID `2408`을 `19212`로 교체했다. 새 프로세스는 같은 App Server thread/turn에 재연결했다. 실제 `/sessions` UI 왕복은 수행하지 않았다. [세션 UI 검증 증거](%LOCALAPPDATA%/discodex/evidence/session-display-2026-11-18/verification.json)

- A: 코드 전환은 완료했다. 이전 스크립트·문자 증거는 제거했지만 PNG fixture 1개는 자동 승인 검토가 삭제를 막아 남아 있다.
- B(기존): 요청·중복·outbox·복구, init 비덮어쓰기, 프로젝트 경로·단일 실행 잠금, cwd와 독립된 중앙 설정, Windows junction cache root 차단, 명령 등록 HTTP payload/error, 4xx 확정 실패와 5xx 불확정 분류, 허용 목록/분할/멘션, mock HTTP token 차단 검사는 통과했다.
- C: 실제 proxy·계정·세션 조회와 가짜 전송의 알림 순서·RPC ID·ping/pong·분할 frame·peer close·RPC timeout, proxy EOF·재접속·공유 daemon 생존을 확인했다. fake stderr drain·handshake timeout·proxy 조기 종료 검사도 통과했다.
- D: daemon에서 세션 생성·맥락 유지·실제 steer, BridgeService의 `/new`와 SQLite 입력/턴/item 귀속을 합성 자료로 확인했다. 동일 본문 구분, 늦은 turn binding의 terminal 상태 보존, 기본 선택 변경 뒤 기존 요청의 목적지·turn 소유 유지, 다른 대화 소유 활성 turn의 steer 차단, 첫 입력 거절 뒤 세션 보존이 회귀 검사로 통과했다. 실제 종료 직후 steer 거절 후 상태 확인·대체 turn 단일 시작, 입력 item 귀속·완료 답변 저장도 확인했다([증거](.discodex/evidence/6d6ace7e-4172-4470-a6a2-568e8bf58426/live-steer-end-race.json)). App Server 실제 wire 순번으로 start/steer ACK와 notification 도착 순서도 확인했다([증거](.discodex/evidence/ddbfa70d-4d02-4876-9a0a-364f5ec839ed/live-ack-event-order.json)).
- E: guild `/new`, `/use` 후 메시지, TXT/PNG `/send`, `/file` 화면 결과를 확인했다. `/file`의 사후 DB ACK lock 실패는 고쳤고 재시작 복구는 `uncertain`으로 확인했다. `/status`, `/sessions`, DM은 사용자가 완료했다고 보고했지만 일부 데이터가 로컬에 없어 미확인이다. 페이지 경계·실제 입력 필터도 미검증이다.
- F: 기존 SQLite/RPC/outbox 복구와 재전송 방지 관문은 통과했다. 실제 `/file` Discord 첨부 뒤 DB lock이 관찰되어 재시작 후 `uncertain`으로 복구했고 재전송하지 않았다. 통제된 실제 Discord 장애 주입은 미완료다.
- G: 기존 배포 후보 doctor의 App Server 4개와 Discord GET 1개는 앞선 후보에서 통과했다. 진행 메시지 소스는 Windows 테스트 54개, live 전용 8개 기본 제외, CLI 통합 검사 1개, fmt, check, Clippy, fast-release 빌드를 통과했고 PID `15440`에 적용했다. 새 진행 메시지와 최종 답변의 실제 왕복도 H 단계의 지정 DM 시험에서 확인했다.
- H: 대화별 프로젝트와 중앙 경로 구현을 완료했다. Windows 테스트 64개와 CLI 통합 검사 1개가 통과했고 live 전용 8개는 제외됐다. fmt·check·Clippy·fast-release가 통과했다. `/use`의 다른 프로젝트 세션 거절과 기존 선택 유지도 모의 `thread/read` 응답으로 검사했다. 중앙 설정 doctor의 App Server 4개와 Discord GET 1개가 통과했다. 기존 PID `15440`을 중지하고 바이너리 SHA-256 `75697f5047cf950a24b95c996cad7f02647c6465f45717a8814c3390a5e42f7a`로 PID `6912`를 시작했다. 시작 로그에서 Gateway·전역 명령 7개·기존 App Server 연결을 확인했다. 지정 DM에서 합성 `/new` 요청의 입력·userMessage·turn 상관관계와 `/file` delivered 기록·첨부를 실제 확인했다. [실제 왕복 증거](%LOCALAPPDATA%/discodex/evidence/1d686125-ea0a-4d75-8ece-e8fe16056f36/discord-live-test.json), [배포 증거](%LOCALAPPDATA%/discodex/evidence/280a32ab-db42-4bee-b087-7b78fef82f4b/verification.json)
