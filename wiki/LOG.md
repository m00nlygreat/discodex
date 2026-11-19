---
role: "프로젝트 관련 중대 결정사항, 새로 알아낸 사실, 방향 변경의 시간순 기록"
usage: "중요한 결정, 새 사실, 범위 변경, 설계 방향 변경이 생기면 날짜별 항목으로 짧게 추가한다. 사소한 작업 로그나 명령 실행 기록은 남기지 않는다."
---

# LOG

## 2026-11-18 — Markdown 첨부 브릿지 빌드 및 교체

- `cargo build --profile fast-release --locked --target x86_64-pc-windows-msvc --target-dir target/markdown-attachment-stage-20261118`로 빌드하고 실행 바이너리를 정식 fast-release 경로에 교체했다. 새 SHA-256은 `38E053BD6361798751D4959D7568C699BABBA20E0AE50B648219BA6A340E68DF`다.
- 기존 PID `13552`를 종료하고 새 PID `18764`를 실행했다. 프로세스 목록에서 새 브릿지와 proxy PID `10692`를 확인했다. 기존 바이너리는 `target/bridge-backup-20261118/discodex-before-markdown-attachment.exe`에 백업했다. App Server daemon은 변경하지 않았다.
- 자동 Markdown 첨부의 실제 Discord 왕복은 수행하지 않았다. [배포 증거](%LOCALAPPDATA%/discodex/evidence/markdown-attachment-bridge-rollout-2026-11-18.json)

## 2026-11-18 — 완료 답변의 Markdown 파일 첨부

- 완료 답변에서 언급된 기존 `.md` 파일을 guild 작업 스레드의 첫 최종 답변에만 첨부하도록 구현했다. 부모 채널 답변에는 파일을 붙이지 않으며 DM은 건너뛴다. 파일 경로는 접수 당시 프로젝트를 기준으로 확인한다.
- SQLite schema v6의 delivery outbox에 첨부 경로를 저장해 재시작 후에도 같은 스레드 대상으로 복구한다. Windows fmt·check·Clippy와 전체 binary test(88 passed, 8 live-only ignored)가 통과했다. mock multipart 요청에서 파일이 스레드에만 붙는 것을 확인했고 실제 Discord 자동 첨부 왕복은 아직 수행하지 않았다.

## 2026-11-18 — 상태 반응 빌드 및 브릿지 교체

- 최신 소스를 `cargo build --profile fast-release --locked --target x86_64-pc-windows-msvc --target-dir target/replacement-stage-20261118`로 빌드했다. 후보 doctor에서 App Server `0.169.0`, 계정·세션 조회, Discord 읽기 전용 검사가 통과했다.
- 실행 경로 `C:\Users\Moon\projects\discodex\target\x86_64-pc-windows-msvc\fast-release\discodex.exe`의 기존 PID `14508`(SHA-256 `D3F71FF905746BE6E5B1226FFEB46644858E8AC51201DC468E6805D52E4FD696`)을 교체했다. 새 PID `13552`의 SHA-256은 `A95619A2D25AA7A728ED06879468FE2931026793D373FAC6CA6F3D0F216B53FA`다. 롤백용 이전 바이너리는 staging 디렉터리에 보존했다.
- 시작 로그에서 Discord 접속, 전역 명령 7개 등록, 기존 App Server 연결을 확인했다. 공유 daemon은 재시작하지 않았다. 상태 반응의 실제 Discord 왕복은 수행하지 않았다. [배포 증거](%LOCALAPPDATA%/discodex/evidence/bridge-reaction-rollout-2026-11-18.json)

## 2026-11-18 — Discord 상태 반응 구성 변경

- 일반 메시지는 접수 즉시 👋를 표시하고 턴이 진행되는 동안 👨‍💻를 유지한다. 도구 사용 시 🧠를, 답변 작성 시 🧠와 ✍️를 함께 표시한다. 최종 전달은 ✔, 실패·중단·확인 필요는 ⚠️로 통일했다. 대기 요청은 턴 시작 전까지 👋를 유지한다.
- 여러 상태 반응이 함께 붙도록 반응 집합을 관리하고, 전환할 때 집합에서 빠지는 반응을 먼저 삭제한 뒤 새 반응을 추가한다. 이전 버전의 👀·⏳·❌ 반응도 다음 동기화 때 정리한다.
- Windows x64 `cargo check --locked --target x86_64-pc-windows-msvc`, `cargo fmt --check`, `git diff --check`를 통과했다. 실제 Discord 왕복은 하지 않았다.
- 새 반응 구성의 실제 Discord 왕복은 아직 확인하지 않았다.

## 2026-11-18 — 수정 fast-release 빌드 및 교체

- `cargo build --profile fast-release --locked --target x86_64-pc-windows-msvc`를 staging target에서 완료하고 산출물을 정식 fast-release 경로로 교체했다. 현재 SHA-256은 `D3F71FF905746BE6E5B1226FFEB46644858E8AC51201DC468E6805D52E4FD696`다.
- 이전 브릿지 PID `280`과 해당 브릿지가 소유한 proxy PID `20036`을 종료했다. 새 브릿지 PID `14508`과 proxy PID `10212`가 실행 중이다. App Server daemon PID `10188`은 계속 실행 중이다.
- 시작 로그에서 Discord 사용자 `문디` 접속, 전역 명령 7개 등록, 기존 App Server 연결을 확인했다. DM·guild의 최종 답변 표시를 확인하는 실제 메시지 왕복과 테스트는 실행하지 않았다.

## 2026-11-18 — DM과 서버 채널의 최종 답변 표시

- DM 완료 처리에서 공통 상태 문구가 답변 본문을 덮던 경로를 제거했다. 정상 완료 때 DM 진행 메시지에는 최종 답변이 남는다.
- 서버 채널에 작업 스레드가 있으면 최종 답변 조각을 부모 채널과 작업 스레드에 각각 내구성 있는 outbox로 게시한다. 부모의 첫 답변 메시지는 첫 답변 조각으로 갱신하고, 나머지 조각도 두 목적지에 보낸다. 성공 상태 문구는 답변을 대체하지 않는다.
- 기존 mock 검사 기대값을 새 표시 동작에 맞췄다. `cargo check --locked --target x86_64-pc-windows-msvc`와 `git diff --check`는 통과했다. 테스트는 실행하지 않았고 운영 봇을 재시작하지 않았으며 실제 Discord 왕복도 하지 않았다.

## 2026-11-18 — Discord 작업 스레드와 요청 대기열

- guild 첫 완료 commentary를 부모 채널 답변과 공개 작업 스레드에 함께 게시하고, 이후 commentary와 최종 조각은 스레드에 순서대로 보낸다. 부모 답변에는 완료·실패·중단·확인 필요 상태를 기록한다. 스레드를 확보하지 못하면 부모 채널 답변 메시지에 최종 답변을 게시한다. DM은 기존 단일 메시지 steer 방식을 유지한다.
- 같은 서버 대화의 작업이 실행 중이면 일반 메시지·첨부와 `/send`를 대기시킨다. 요청 시점 프로젝트·세션·목적지·첨부·`/send` 설정은 고정한다. 이전 결과 전송과 부모 상태 편집을 기록하고 세션 유휴를 확인한 뒤 다음 요청을 시작하며, Discord 전송 실패 뒤에도 대기열을 잇는다.
- SQLite schema v5에 실제 입력 channel, 대기 순번, 부모 답변·작업 스레드 ID와 스레드 생성 상태를 기록한다. `queue_preparing` 요청은 재시작 때 안전하게 대기로 되돌리고, 입력·게시가 시작된 뒤 결과가 불확정이면 자동 재전송하지 않는다. 읽기 전용 doctor는 text/news channel 권한을 검사한다.
- Windows 검증은 fmt·check·test(85 passed, 8 live-only ignored)·Clippy와 fast-release 빌드가 통과했다. CLI 통합 검사 1개도 통과했다. fast-release 실행 파일 SHA-256은 `BB086DEAF3105694785529C3B070FB205CD402973234A7252DC8EFCF0173E02A`다. Serenity 의존성의 deprecation 경고 3개가 남아 있다.
- 후속 대기열 테스트는 실행 중 프로젝트·세션 선택을 바꾼 뒤에도 접수 당시 프로젝트·세션·목적지·이미지 첨부 경로·`/send` 모델 설정이 그대로 다음 App Server 입력에 포함되는지 확인했다.
- 이번 변경의 실제 Discord 왕복과 운영 프로세스 교체는 하지 않았다. 사용자가 지정한 전용 테스트 채널·세션에서 합성 입력으로 최종 확인할 수 있도록 바이너리를 준비했다. 단계별 근거와 남은 검증은 [GOAL.md I단계](../GOAL.md#i-discord-작업-스레드와-요청-대기열)에 기록했다.
- 후속 읽기 전용 doctor에서 fast-release 후보의 hash와 일치, App Server `0.169.0`, 공유 daemon 생존, Discord 인증 및 설정 guild 채널 권한을 확인했다. 설정된 유일 guild 채널은 private `#notification`이며 실제 사용자 요청이 오가는 기록을 확인해 전용 합성 시험 채널로 간주하지 않았다. 현재 실행 중인 PID `19212`도 이전 실행 파일(hash `147560FDF97E8C52DC5398ED0FF041C8E0E518AC61E4B0C7F92685345D84E1D6`)을 사용 중이지만, 진행 중 요청에 영향을 줄 수 있어 새 후보로 교체하지 않았다. 새 메시지는 보내지 않았다.
- 이후 사용자의 진행 요청에 따라 기존 브릿지 PID `19212`를 fast-release PID `3688`로 교체하고 기존 App Server daemon은 그대로 사용했다. 허용된 `#notification`에서 새 `/new` 세션으로 synthetic 요청을 보내 첫 commentary의 채널 부모 메시지와 공개 스레드, 동일 첫 스레드 메시지, 60개 marker 및 최종 답변 전달을 확인했다. final outbox `delivered` 뒤 부모 메시지는 `✔ 완료 · 스레드에서 답변 보기`로 갱신됐다.
- SQLite request·turn·progress·outbox ID와 전달 상태를 합성 증거에 기록했다. `/use`로 기존 대화 선택 세션 `01a1e982-17a7-7ba0-9b5e-21383e01c577`을 복원했다. 동시 live 대기 입력은 수행하지 않았고, 큐 순서·편집 후 다음 요청 시작·전달 실패 후 진행은 mock Discord/App Server 검사로 확인했다. [live smoke 증거](%LOCALAPPDATA%/discodex/evidence/discord-thread-queue-live-2026-11-18/verification.json)
- `/project set`·`/use` 모달을 여는 Discord 최초 응답에서 요청 실패 로그 4건을 확인했다. 이전 로그는 reqwest 오류 종류를 보존하지 않아 원인은 확정할 수 없다. 최초 응답 예산을 2.5초로 늘리고 연결 시간 제한을 1초로 설정했으며, 연결 성립 전이라고 분류된 오류만 같은 기한 안에서 한 번 재시도한다. 시간 초과와 전송 결과가 불명확한 오류는 재전송하지 않는다.
- 수정 바이너리를 fast-release로 빌드해 PID `280`으로 실행했다. Gateway 연결·명령 등록·App Server 재연결 로그와 읽기 전용 doctor가 통과했다. SHA-256은 `ce3d4f2ef2d1850d6981ae5d6fc4bd1c76795c328db4a7e75c720924b1e46b38`이다. Windows fmt·85개 단위 테스트·CLI 통합 1개·Clippy가 통과했고 live 전용 8개는 제외했다. 수정 후 모달 왕복은 아직 사용자 실사용으로 확인하지 않았다.

## 2026-11-18 — Discord 세션 표시를 title·preview 중심으로 변경

- `/sessions` 목록에서 ID 대신 title·preview와 상태를 표시한다. `/use`·`/send` 선택 메뉴도 title을 label, preview를 description으로 보이며 내부 thread ID는 Discord select value에만 둔다.
- 목록에 없는 세션은 title·preview의 유일한 일치 검색으로 선택할 수 있다. 기존 ID 입력은 보조 경로로 유지하고, `/use` 확인 응답은 ID 대신 사람이 읽는 title·preview를 표시한다. 재시작 직전 진행 중이던 요청은 같은 App Server thread/turn ID로 `running/inProgress` 상태에 남았고 재연결 기록이 저장됐다. 실제 `/sessions` 명령은 이번 작업 중 발신하지 않았다. [검증 증거](%LOCALAPPDATA%/discodex/evidence/session-display-2026-11-18/verification.json)
- Windows 전체 검사 78개와 CLI 통합 1개가 통과했고 live 전용 8개는 제외됐다. fmt·Windows check·Clippy도 통과했다. fast-release doctor의 App Server·Discord GET 확인 후 이전 PID `2408`을 중지하고 새 PID `19212`를 실행했다. 새 바이너리 SHA-256은 `147560FDF97E8C52DC5398ED0FF041C8E0E518AC61E4B0C7F92685345D84E1D6`이다.

## 2026-11-18 — 진행 브리핑과 세션 미선택 왕복 검증 완료

- 최신 fast-release 브릿지 PID `2408`의 SHA-256은 `2320B3462F318A7C0F596E3FE8D815054EBBB88AB4E173EA637CF49761DE0E19`이다. App Server `0.169.0` 연결과 read-only doctor 검사를 확인했다. mock 기반 Windows 검사 75개, CLI 통합 1개, fmt·check·Clippy·fast-release가 통과했다.
- 진행 브리핑은 완료 `phase=commentary` 본문만 정확한 thread/turn/item 귀속으로 받고, 현재 한 Discord 메시지를 최종 답변까지 수정한다. sentence splitter와 `source_part` 순번은 향후 Discord thread 안의 문장별 메시지 게시를 위해 남겼으며 실제 thread 생성·발신은 미구현이다.
- 구현 경계를 재확인해 문장 분리와 Discord 발신 sink를 구분했다. 현재 flush는 여러 outbox 행도 한 턴 메시지로 합친다. 미래 thread 발신은 턴별 thread ID의 저장·복구와 각 행의 개별 발신/message ID 기록을 이 지점에서 연결하도록 코드 주석과 outbox 순번 검사를 보강했다. 현재 Discord 동작은 바꾸지 않았다. 관련 Rust 검사 11개와 `cargo fmt --all -- --check`가 통과했다.
- 지정 DM에서 선택 세션으로 실행한 R2 요청은 최종 marker가 기존 진행 메시지 ID `1572303004508622981`에 수정됐고 요청 상태는 `completed`, 최종 outbox는 `delivered`였다. 해당 turn의 commentary update 행은 없으므로 새 진행 본문 전송 증거로 세지 않는다.
- 지정 DM에서 선택 세션을 비운 뒤 일반 메시지 요청을 처리했다. App Server `0.169.0`에서 새 thread를 만들었고 `clientUserMessageId`와 실제 `userMessage` item ID가 요청 UUID로 일치했다. 기본 프로젝트에서 세션을 자동 생성·선택하고 요청을 완료했다. 실제 완료 `phase=commentary` 2개와 최종 marker 답변이 모두 Discord message ID `1572423583744000051` 하나를 사용했으며, DM을 새로고침해 최종 marker로 수정된 표시를 확인했다. 최종 outbox는 `delivered`, request/turn은 `completed`였다.
- Discord 입력란의 기존 초안이 중복되어 실제 요청 본문에는 앞선 SS1 문자열과 여분의 `T`가 섞였다. 따라서 sessionless 경로와 귀속·편집은 입증했지만 깨끗한 단일 marker 본문 입력은 입증하지 않았다. 최종 수정 뒤에도 SQLite의 `turns.delivery_status=pending`, progress `outcome=running` 값이 남아 있어 evidence에 별도 기록했다. 검증 전 세션 선택은 진행 중 요청·turn이 없음을 확인한 뒤 원래 thread로 복구했다. [검증 증거](%LOCALAPPDATA%/discodex/evidence/progress-commentary-2026-11-18/verification.json)
## 2026-11-18 — 한 메시지 진행 브리핑으로 정정

- 사용자의 의도를 반영해 commentary 문장별 새 메시지 발신을 되돌렸다. 첫 실제 commentary에 턴별 진행 메시지 하나를 만들고 후속 commentary는 같은 Discord message ID를 수정한다. 최종 답변·실패·중단 결과도 같은 메시지를 수정하며, 확정된 수정 거절 때만 별도 outbox 메시지로 보낸다.
- App Server의 `phase=commentary` 완료 본문과 정확한 thread/turn/item 귀속은 유지한다. raw reasoning, reasoning summary, plan, 도구 인수·실행 출력을 보내지 않는다. 재시작·중복·허용 목록·원래 목적지 검증을 유지한다.
- source part/문장 분리 helper와 각 업데이트의 발신 행을 남겨 향후 Discord thread 안에서 문장별 메시지를 보내는 레이아웃을 추가할 수 있게 했다. 현재 thread 발신은 구현 범위가 아니다.
- mock Discord/App Server 검사에서 일반 메시지·`/new`·`/send` 대화 분리, 한 턴의 동일 message ID 수정, 최종 답변 덮어쓰기, private payload 비노출, 오류 수정과 불확정 중복 방지를 확인했다. Windows 단위 75개와 CLI 통합 1개, fmt·check·Clippy·fast-release가 통과했다. 실제 Discord 발신과 재배포는 하지 않았다.

## 2026-11-18 — DM 세션 상태와 진행 메시지 검증 정정

- 처음 DM에 보낸 `X`는 이전 `/new`에서 대화에 선택해 둔 thread를 사용했다. 따라서 기본 프로젝트의 자동 세션 생성은 이 실제 왕복으로 검증되지 않았다. SQLite의 대화별 선택 상태와 요청 thread를 대조해 기존 live 기록을 정정했다.
- `X`의 최종 답변이 진행 메시지를 수정한 것은 Discord 화면과 저장 상태에서 확인했다. 다만 그 짧은 입력에는 reasoning summary가 없어 실제 중간 요약 문구는 확인하지 못했다.
- 중복 입력 뒤 보낸 R2 합성 요청은 단일 문장으로 접수되어 선택 세션의 도구 작업 단계까지 진행했다. 현재 문구는 일반 단계 안내이며 최종 응답·편집은 아직 대기 중이다. 첫 marker는 본문이 네 번 중복되어 `blocked_busy`였으므로 성공 검증에서 제외했다. [후속 검증 증거](%LOCALAPPDATA%/discodex/evidence/ff275e98-6821-4868-a91c-c91df5b7c1e2/followup-verification.json)

## 2026-11-18 — 첫 메시지 자동 세션과 진행 요약

- 선택 세션이 없는 일반 메시지는 접수 프로젝트에 세션을 만들고 첫 입력을 보낸다. 대화별 잠금 뒤 선택을 다시 확인해 동시 첫 입력이 중복 세션을 만들지 않게 했다.
- 진행 체크리스트를 자연어 안내와 App Server의 summary=concise reasoning summary로 바꿨다. raw reasoning·plan·commentary·도구 원문은 발신하지 않는다.
- 최종 답변 첫 조각으로 진행 메시지를 수정한다. 수정 성공과 outbox 완료·메시지 고정을 한 DB 트랜잭션으로 기록하고, 수정 결과가 불확정이면 재발신하지 않는다. SQLite schema v2→v3 마이그레이션을 추가했다.

## 2026-11-17 — 지정 DM 합성 왕복

- 사용자가 지정한 DM에서 새 `/new` 세션에 합성 marker 요청을 보냈고, 실제 진행 메시지와 최종 marker 답변을 확인했다. 요청 상태는 `completed`; `client_user_message_id`를 실제 userMessage item/thread/turn과 대조했다. 프로젝트 경로는 중앙 `default_project_root`였다.
- 중앙 운영 증거 폴더의 합성 TXT를 `/file`로 같은 DM에 전송했다. SQLite 전달 상태 `delivered`, 목적지 DM, 프로젝트 경로, Discord 첨부 message ID를 대조했고 UI에서 파일 marker를 확인했다. [왕복 증거](%LOCALAPPDATA%/discodex/evidence/1d686125-ea0a-4d75-8ece-e8fe16056f36/discord-live-test.json), [DB 상관관계](%LOCALAPPDATA%/discodex/evidence/1d686125-ea0a-4d75-8ece-e8fe16056f36/bridge-db-correlation.json)

## 2026-11-17 — 대화별 프로젝트와 중앙 운영 데이터

- 설정·SQLite·로그·캐시·진단·운영 증거의 루트를 `%LOCALAPPDATA%\discodex`로 옮기고 schema v3에 필수 절대 경로 `default_project_root`를 추가했다. `init`, `doctor`, `run`의 현재 디렉터리·`--project` 의존성을 제거했다. 기존 프로젝트의 `.discodex`는 이동·수정하지 않는다.
- SQLite에 대화별 프로젝트·선택 세션·프로젝트 변경 번호를 저장한다. 요청과 파일은 접수 당시 프로젝트 경로를 보존한다. `/project set`·`reset` 권한, 미존재 경로의 10분 사용자 확인, stale 모달·중복·재시작 처리, 프로젝트별 세션 분리를 구현하고 결정적 검사를 추가했다.
- 초회 전체 테스트에서 경로 표기 기대값과 테스트 파일 기록 대화 키 fixture 오류가 드러나 수정했다. 최종 Windows 검사 64개와 CLI 통합 검사 1개, fmt·check·Clippy가 통과했고 live 전용 8개는 기본 제외했다. Windows fast-release도 통과했다. `/use`에서 다른 프로젝트의 `thread/read.cwd`를 확인해 세션을 거절하고 기존 선택을 보존하는 mock 검사를 추가했다.
- 중앙 설정을 새로 만들고 이전 프로젝트 설정에서 Discord 인증·허용 목록과 모델/추론 기본값을 복사했다. 이전 설정과 프로젝트 `.discodex`는 수정하지 않았다. 중앙 doctor의 App Server 검사 4개·Discord GET 1개가 통과했다.
- 기존 PID `15440`을 중지하고 fast-release SHA-256 `75697f5047cf950a24b95c996cad7f02647c6465f45717a8814c3390a5e42f7a`로 PID `6912`를 시작했다. 로그에서 Discord Gateway, 전역 명령 7개, 기존 App Server 연결을 확인했다. 공유 daemon은 계속 실행 중이다. [운영 증거](%LOCALAPPDATA%/discodex/evidence/280a32ab-db42-4bee-b087-7b78fef82f4b/doctor.json)
- 지정 테스트 채널/DM이 없어 실제 Discord 입력·파일 왕복은 수행하지 않았다.
- 재점검에서 Windows 테스트 64개·CLI 통합 검사 1개, fmt, diff check가 통과했다. fast-release `doctor`를 프로젝트 밖 `C:\Windows\Temp`에서 실행해 중앙 설정과 진단 5개를 확인했고, 실행 중인 PID `6912`와 바이너리 해시도 일치했다. 계획이 요구하는 사용자 지정 테스트 대화 ID는 아직 없어 실제 왕복은 사용자 입력 대기다. [추가 doctor 증거](%LOCALAPPDATA%/discodex/evidence/280a32ab-db42-4bee-b087-7b78fef82f4b/doctor-outside-project.json), [검증 요약](%LOCALAPPDATA%/discodex/evidence/280a32ab-db42-4bee-b087-7b78fef82f4b/verification.json)

## 2026-11-17 — 턴별 Discord 진행 메시지

- 일반 메시지·`/new`·`/send`의 App Server 턴마다 진행 메시지 하나를 둔다. 이벤트 종류와 phase로 요청 검토·선택적 계획·도구 작업·답변 작성만 표시하며 본문·추론·commentary·도구 payload는 포함하지 않는다. steer와 재연결은 SQLite에 보관한 같은 Discord message ID를 사용한다.
- `turn_progress_messages` 추가 테이블에 목적지·단계·전달 outcome·Discord 확인 상태를 저장한다. 생성 응답이 불확정이면 중복 생성을 막고, 확인된 메시지 수정은 재연결 후 동기화할 수 있다. 완료 표시는 terminal turn과 최종 outbox 전달을 모두 확인한 뒤 기록한다. 반응과 기존 결과 outbox는 유지한다.
- Windows 테스트 54개, live 전용 8개 기본 제외, CLI 검사 1개, fmt·check·Clippy·`fast-release` 빌드가 통과했다. 실제 Discord 왕복은 새 진행 메시지에 대해 확인하지 않았으며, 이번 시험은 로컬 mock만 사용했다.
- 검증한 `fast-release` 바이너리로 운영 브릿지를 교체했다. 이전 PID `8356`을 종료하고 PID `15440`을 시작했으며, Discord Gateway·전역 명령 6개 등록·기존 App Server 연결을 시작 로그에서 확인했다. 진행 메시지의 실제 Discord 왕복은 전용 테스트 대화가 지정되지 않아 실행하지 않았다. [운영 증거](../.discodex/evidence/5fe45bc5-8a61-4316-9b79-9f15c49857cb/bridge-progress-rollout.json)

## 2026-11-17 — 상태 반응 전환 순서

- 상태가 바뀔 때 이전 반응을 먼저 삭제하고 새 반응을 추가하도록 바꿨다. 이전 반응이 이미 없는 404는 정상으로 처리하며 다른 삭제 오류가 나면 새 반응을 추가하지 않는다.
- Windows x64 release 빌드 후 기존 PID `6552`를 PID `8356`으로 교체했다. SHA-256은 `0AD66B21CE738576C5C8D239672D0BEEBEBD9F1E62FC38F7B872B580E9A2F4FD`이며, 시작 로그에서 Discord Gateway·전역 명령 6개·기존 App Server 연결을 확인했다. 실제 상태 반응 왕복은 실행하지 않았다. [운영 증거](../.discodex/evidence/00b359f8-907f-43dc-bcb5-be9ff5b40c7d/bridge-status-reaction-order-rollout.json).

## 2026-11-17 — Discord 요청 상태 반응

- 설치된 App Server `0.169.0` `ThreadItem` schema에 맞춰 일반 메시지 상태 반응을 구현했다: 👀 턴 진행, 🧠 도구 item 실행, ✍️ 답변 item 생성, ✔ 결과 전달 완료, ⚠️ 확인 필요, ❌ 실패·중단. 상태 전환 때 기존 반응을 먼저 삭제한 뒤 새 반응을 추가하고 주기적인 commentary 진행 메시지는 보내지 않는다.
- 일반 메시지의 접수 확인 텍스트를 없앴다. `/new`·`/send` 모달은 성공 확인 ephemeral 응답을 지우고 최종 답변만 남긴다. slash/modal 입력은 원본 메시지에 반응을 달 수 없어 상태 반응은 일반 메시지 입력에 한정한다.
- Windows x64 release 빌드를 성공시키고 기존 PID `4292`를 새 바이너리 SHA-256 `4234B5739709E16F7091F6C01B96BC09B829CDC351E91FA5362AE6597A5754AA`, PID `6552`로 교체했다. 시작 로그에서 Discord Gateway, 전역 명령 6개, App Server `0.169.0` 연결을 확인했다. 실제 Discord 메시지의 반응 왕복은 실행하지 않았다. [운영 증거](../.discodex/evidence/067ea9ca-ba71-49fd-a202-2101367e6c6b/bridge-status-reaction-rollout.json).

## 2026-11-17 — 세션 제목 표시 수정

- `/use`·`/send` 셀렉트가 모든 세션을 `제목 없음`으로 표시한 원인은 변환 코드가 존재하지 않는 `title` 필드를 읽은 것이었다. App Server `0.169.0`의 `thread/list` schema는 사용자 지정 제목을 `name`, 기본 미리보기를 `preview`로 정의한다.
- 표시 제목은 `name` 우선, 빈 경우 `preview`, 둘 다 비면 `제목 없음`으로 처리하도록 수정했다. `cargo check --locked`와 Windows release 빌드가 통과했다. 전체 테스트는 실행하지 않았다.
- 새 release PID `4292`에서 Gateway, 전역 명령 6개, App Server `0.169.0` 연결을 확인했다. SHA-256은 `466D92C27FD37E1F450EA61FC743A2D98153D34AF6BB2AC5925B3B8EE607F8A8`이다. Discord 모달에서 제목 표시를 직접 왕복 검증하지 않았다.

## 2026-11-17 — Discord 입력 모달 UX

- `/new`, `/use`, `/send`, `/file` 입력을 모달로 바꿨다. `/use`·`/send` 모달은 현재 프로젝트 세션을 최대 25개 셀렉트로 표시하며, 목록 밖 세션은 ID 보조 입력란을 제공한다. 첨부 입력은 일반 채팅 메시지를 현재 선택 세션에 보내는 흐름으로 둔다.
- 모달 표시 응답은 Serenity 빌더 대신 Discord interaction callback API에 JSON을 직접 POST한다. 모달 제출의 선택값을 보존하려고 Serenity 0.12.5를 로컬 vendor 패치해 원본 component JSON을 파싱 결과와 함께 유지한다.
- 세션 셀렉트는 사람이 알아볼 수 있도록 제목을 표시하고, ID는 선택값으로만 전달한다. 목록 밖 ID 입력은 보조 입력란에서만 받는다.
- `cargo check`를 통과했다. Serenity 0.12.5에서 deprecated 항목 경고 3개가 나오며 Discord 왕복은 아직 확인하지 않았다.
- 최소 지원 toolchain Rust 1.89.0에서도 `cargo +1.89.0 check --locked`가 통과했다. 모달 Discord 왕복은 지정 테스트 세션과 채널이 없어 검증하지 않았다.
- 최신 Windows release 바이너리를 적용해 PID 17908을 실행했다. 시작 로그에서 Gateway 연결, 전역 명령 6개 등록, App Server 0.169.0 연결을 확인했다. 실행 파일 SHA-256은 `1B33590D97A2933DB4CBF7C7CCAA041772174273656C4BB7A2145171B298AE32`이다. 모달 `/use`·`/send` 실제 왕복은 아직 검증하지 않았다.
- `/use`·`/send` 모달 진입 전에 매번 `thread/list` 전체를 기다리던 경로가 1.2초 제한을 넘길 수 있었다. 연결 시 조회한 세션을 캐시하고 모달에서 재사용하도록 바꿨으며, 오래된 캐시는 백그라운드 갱신하고 현재 대화의 기본 세션을 셀렉트 상단에 우선 표시한다. `cargo check --locked`가 통과했다.

## 2026-11-17 — 세션별 모델·추론 깊이 명령 옵션

- `/new`, `/use`, `/send`에 선택 `model`, `reasoning_effort` 항목을 추가했다. 옵션은 SQLite의 세션별 설정으로 저장되고 생략 시 기존 값이 유지된다. `default`는 프로젝트 설정 또는 daemon 기본값을 복원한다.
- 새 턴은 세션 설정 → 프로젝트 설정 → daemon 기본값 순으로 모델/추론 깊이를 받는다. `/new` 첫 턴에는 바로 반영하고, 진행 중인 턴에 `/send`로 넣은 steer에는 적용하지 않는다. `/status`는 유효한 설정을 표시한다.
- `cargo check --locked --target x86_64-pc-windows-msvc`와 Windows release build를 통과했다. 새 프로세스 PID 7116이 Discord에 연결하고 전역 명령 6개를 교체했다. 옵션 왕복은 사용자 검토를 위해 남겨 둔다. 실행 파일 SHA-256은 `3f836832436dca374c30c6199af56cc282214d5cb4ad8e5833082f9391521993`이다.

## 2026-11-17 — 추론 깊이 설정 추가

- `.discodex/config.toml`의 선택 항목 `app_server.reasoning_effort`를 추가했다. 빈 값은 기존 daemon/model 기본값을 사용하고, 값이 있으면 모델이 지원하는 `turn/start.effort`로 전달한다. 이미 진행 중인 턴의 steer에는 적용하지 않는다.
- 현재 App Server `0.169.0` schema에서 `TurnStartParams.effort`가 모델별 non-empty 문자열로 정의됨을 확인했다. schema v2와 기존 설정은 필드 기본값으로 유지해 마이그레이션 없이 읽는다.
- cargo check, release build와 read-only doctor를 통과했다. 전체 test suite는 반복하지 않았다. 최신 후보 SHA-256은 342298b9b9b85655eec0c3ae58475148a5f19873eadb2bae0c51c9aa140f9803, doctor 증거는 ../.discodex/evidence/e6c2c390-bcab-4026-b413-5c53e4c279b1/doctor.json이다. Discord GET와 App Server 검사 5개가 통과했다.

## 2026-11-17 — Discord 왕복과 파일 ACK 복구

- 사용자가 `.discodex/config.toml`에 token을 저장한 뒤 release 후보 doctor에서 App Server 4개와 Discord GET 1개가 통과했다. 수정 후보 doctor `3bb035fd-965c-477e-a840-b63d80c82e27`에서도 같은 검사가 통과했고 bot 인증·channel 권한·허용 DM 구성도 확인했다. 자격 증명은 로그·증거에 기록하지 않았다.
- 허용 guild에서 `/new` 응답 marker를 확인했고 입력·item·turn·delivered outbox·Discord message ID가 일치했다. 이후 `/use`로 해당 세션을 선택한 뒤 보낸 `DISCODEX-USE-7392` 메시지도 완료되어 요청·item·turn·outbox ID를 대조했다.
- `/send`에 합성 TXT·PNG를 첨부해 각각 입력 ID·turn ID·파일 형식/크기·응답 marker·Discord message ID가 연결됨을 확인했다. progress 메시지와 사용 중인 다른 Codex thread를 `blocked_busy`로 안전 차단한 결과도 기록했다. [증거](../.discodex/evidence/f312d206-e94e-4893-a9d6-622583bad751/discord-attachments-roundtrip.json)
- `/file`의 `synthetic-test.txt` 첨부는 사용자 제공 화면에 표시됐다. interaction `1572043567323553882` 뒤 Discord 첨부는 보였지만 로컬 `delivered` ACK 저장에서 `database is locked`가 발생해 DB 행은 `sending`으로 남았다. 중복 전송은 하지 않았다. 수정 release로 재시작한 뒤 행은 `uncertain`으로 복구됐고 자동 전송되지 않았다. 매 연결마다 `journal_mode=WAL`을 적용하던 코드를 DB 초기화 시 한 번 적용하도록 바꾸고, 업로드 성공 후 ACK 저장이 실패하면 slash 응답이 업로드 실패로 오인시키지 않도록 고쳤다.
- Windows 단위 검사 48개와 CLI 통합 검사 1개, `fmt`, Clippy가 통과했다. 전체 검사에서 steer 종료 경합 검사 한 차례가 실패했지만 해당 검사를 단독 재실행하고 전체 suite를 다시 실행한 결과 모두 통과했다. release SHA-256은 `2854509260e3f694b637936a3bb744b5612221be461d8d5dc09d611a123155d9`이다.
- 사용자는 `/status`, `/sessions`, DM 시험도 실행했다고 보고했다. 로컬 DB에서 확인 가능한 입력은 지정 guild뿐이어서 DM 일반 메시지 및 slash 상호작용 결과는 미확인으로 남겼다. 페이지 경계 목록, 분할 답변, 실제 Gateway 입력 필터와 통제된 장애 주입도 미검증이다.

## 2026-11-17 — 실제 steer 종료 경합 확인

- App Server `0.169.0` 전용 합성 세션에서 BridgeService가 활성 turn 종료 직후 보낸 steer의 JSON-RPC 거절을 확인했다. thread 상태를 다시 읽고 대체 `turn/start`를 한 번 실행했으며, 실제 user item·turn ID·완료 답변이 원래 요청에 연결됐다. 허용 목록 밖 합성 목적지여서 Discord 발신은 차단됐다. [증거](../.discodex/evidence/6d6ace7e-4172-4470-a6a2-568e8bf58426/live-steer-end-race.json)
- 별도 합성 세션에서 WebSocket reader의 실제 프레임 수신 순번을 기록했다. `turn/start` ACK 뒤 `turn/started`, `turn/steer` ACK 뒤 요청 user item 알림이 왔으며 입력 두 개의 item ID와 최종 답변을 확인했다. [증거](../.discodex/evidence/ddbfa70d-4d02-4876-9a0a-364f5ec839ed/live-ack-event-order.json)
- 첫 시험에서 진행 알림도 저장된 요청 목적지의 허용 목록을 검사해야 함을 확인해 차단을 적용했다. Windows 테스트 48개, live test 8개 기본 제외, CLI 통합 검사 1개, fmt·Clippy가 통과했다. release 후보 SHA-256은 `f9723bc9e78069990f479ffd8cb1126e5019a23ddecc562fffdcbba168361edf`이며 [doctor 보고서](../.discodex/evidence/08873049-afda-404d-90ef-69d3ea940bc7/doctor.json)에서 App Server 검사 4개가 통과했다. Discord 왕복 검증은 미완료다. `.discodex/config.toml`의 token은 비어 있다.

## 2026-11-17 — Discord 테스트 설정 재확인

- 허용 channel/DM ID는 프로젝트 설정에 있으나 `.discodex/config.toml`의 `discord.token`은 빈 값이다. 사용자 확인 후 재검사했지만 Discord 인증·왕복은 시작할 수 없었다. token을 채팅으로 요청하거나 노출하지 않으며, 설정이 저장되면 doctor와 허용된 테스트 대화의 합성 왕복을 이어간다.
- local Discord HTTP 200 뒤 outbox ACK 저장을 SQLite trigger로 실패시켰다. 재시작 분류는 `uncertain`으로 남고 재전송 대상이 생기지 않는 회귀 검사가 통과했다. 전체 Windows 테스트는 앞서 36개 통과했으며, 이 신규 테스트와 Clippy도 별도로 통과했다.
- 기존 4xx mock을 두 조각 답변으로 바꿔 앞 조각 실패가 뒤 조각 전송을 막고 전체를 `failed`로 남기는 것을 확인했다. 발신 경계 테스트 3개와 Clippy가 통과했다.
- 기본 세션을 바꾼 뒤에도 SQLite의 진행 중 요청은 원래 channel·작성자·conversation·turn 소유를 유지한다. 선택 변경과 귀속을 묶은 회귀 검사가 통과했다.
- `daemon version` fixture가 `stopped` 상태와 미지원 버전을 거부하며, codex 실행 파일 부재와 새 세션 생성 ACK 유실도 검사했다. 새 세션 뒤 첫 turn이 거절돼도 생성된 세션 선택을 보존하며 자동 재생성하지 않고, 다른 Discord 대화가 소유한 활성 turn은 steer하지 않는다. turn 종료 시점의 steer가 `turnNotActive`로 거절되면 새 turn을 한 번만 시작한다. `turn/start` ACK 유실과 서버 accepted 뒤 SQLite turn binding 실패는 모두 `uncertain` 상태로 보존되고 재전송되지 않는다. RPC 의도 기록 실패 시 App Server write 경계를 호출하지 않는다. 당시 Windows 테스트 48개, CLI 통합 검사 1개, fmt·Clippy가 통과했다. 당시 release 후보 SHA-256은 `2c0670de3e91a1458c9ec7c93a5a5a7a797623d713dee0b0d86acdf17c2c200d`이며 [doctor 증거](../.discodex/evidence/238214ed-930e-4a34-af41-cdf27e8b2960/doctor.json)에서 App Server 검사 4개는 통과했다. Discord token이 비어 Discord 검사는 실패했다. 이후 결과는 위 새 항목을 따른다.

## 2026-11-16 — release 후보 최종 점검

- BridgeService 재생성 뒤 actual App Server에서 완료 turn의 client ID·item·answer를 복구해 local Discord mock으로 보내는 것을 확인했다. mock HTTP 500 뒤 outbox와 요청은 `uncertain`으로 남고 재전송되지 않았다. [증거](../.discodex/evidence/1b1e15c4-55ab-4ca4-8a65-4cf8631e3c14/bridge-restart-recovery.json). Discord command registration의 Serenity HTTP route/payload/401도 mock proxy로 검사했고, confirmed 4xx와 5xx delivery status를 구분하도록 고쳤다. 기본 Windows 테스트 36개와 CLI 통합 검사 1개, fmt·Clippy가 통과했다.
- turn 완료 이벤트가 RPC 응답보다 먼저 저장된 상태에서 늦은 `bind_turn`이 완료 상태를 `running`으로 덮지 않도록 고쳤다. ACK 뒤 서버 상태를 확인해 경합 중 놓친 완료 결과를 회수한다. SQLite 회귀 테스트 1개가 통과했다.
- late-turn-binding 경합 수정 후 새 release 후보를 빌드했다. [doctor 증거](../.discodex/evidence/04d40cb7-636b-4e82-b528-3c70ad55c4ae/doctor.json)는 App Server proxy·account/read·thread/list·공유 daemon 생존을 통과했다. 후보 SHA-256은 `4f90a30ad42e1a9e7161d735b5d6f7bfdeeb89ef28f87b009f551675da28ac6a`; Discord token이 비어 Discord 검사는 실패했다.
- 이전 release 후보 SHA-256은 `3dd0460991093e014a744ae6e61c06345956b40a5fd762293499a964f6690800`이다. [doctor 증거](../.discodex/evidence/7e2b8f0e-8fff-4968-b1af-a25762ec80e3/doctor.json)에서 App Server `0.169.0` 검사와 proxy 종료 후 daemon 생존은 통과했다. Discord token이 비어 Discord 검사는 실행되지 않았다.
- F 관문에서 합성 활성 turn 실행 중 연결을 닫고 재접속해 `inProgress` 상태와 완료 marker를 회수했다. [증거](../.discodex/evidence/17ce2c30-bf7a-4796-98be-a9ab6877ee34/active-turn-reconnect.json). 다른 cwd의 `--project`, Windows junction 차단, proxy가 stderr를 내고 handshake 전에 종료하는 경우도 검사했다. Windows 테스트 32개·CLI 통합 검사 1개·fmt·Clippy가 통과했다.
- 앞선 release 후보 SHA-256은 `57a49c448d939964b2bfc944d9e28d41f65bc17ff6f4d2175f1e2624e91c1b1f`였다. `.discodex/evidence/10c4c362-66af-4beb-a7c2-26d3241a17d2/doctor.json`에서 App Server `0.169.0`의 proxy·계정·세션 검사와 proxy 종료 후 daemon 생존은 통과했다. Discord token이 설정 파일에서 비어 GET 검사는 실행되지 않았다.
- 실제 proxy 프로세스만 종료한 뒤 EOF와 재접속을 확인했다. account/read·thread/list가 통과했고 daemon도 계속 실행됐다. 증거는 `.discodex/evidence/54a9ee3b-31e7-4ec9-8191-016f6b98924c/proxy-eof.json`이다. fake stderr drain과 handshake timeout 검사도 추가했다.

- 코드 검토에서 활성 턴 조회의 응답 필드 오류와 재연결 중 outbox 중복 발신 가능성을 찾아 수정했다. 복구는 backend 검증 뒤 실행하고, 캐시 정리도 검증 뒤로 옮겼다. item 완료 이벤트가 늦게 도착해도 terminal turn의 결과를 다시 확인한다.
- Discord callback 종료 drain(최대 20초)과 Windows junction을 포함한 reparse point 캐시 제외를 구현했다. 가짜 WebSocket에서 분할 프레임·peer close·RPC timeout과 notification/응답 순서, 숫자·문자열 ID, ping/pong을 확인했다. 동일 본문 입력 귀속, 프로젝트 루트 경로, 잠금, 명령·허용 목록·분할·멘션 설정, 캐시 외부 경로 차단·로컬 파일 준비, mock HTTP token redaction 검사를 추가했다. 테스트 30개와 Clippy가 통과했다. HTTP API base는 production에서 Discord v10을 고정하고 테스트에선 local mock으로 교체 가능하게 분리했다.
- 이전 release 후보 doctor에서 App Server proxy·account/read·thread/list·proxy 종료 후 daemon 생존을 통과했다. Discord token이 비어 Discord GET은 실행되지 않았다. 당시 증거는 `.discodex/evidence/a8123caa-3ddf-47ee-a0c9-40a812ecad3b/doctor.json`이다. 최신 후보와 doctor는 위 기록을 따른다.
- 실제 daemon `0.169.0`에서 합성 세션 `01a1e46d-01f1-7160-b24f-3686f26f4d20`의 첫 turn·맥락 유지·실제 steer를 확인했다. BridgeService `/new`의 SQLite `clientUserMessageId`·userMessage item·turn ID 일치도 별도 세션에서 검증했다. 기록은 `.discodex/evidence/0ac1eba3-0a8e-4c90-9474-194b36cc4cd5/live-session.json` 및 `.discodex/evidence/d09fbd76-7863-456b-b314-7f6d48d55b8c/live-bridge.json`이다. BridgeService 검증의 synthetic destination은 허용 목록 밖이어서 Discord 발신은 하지 않았다.
- 지정 channel/DM ID는 프로젝트 설정에 저장되어 있으나 현재 프로젝트 `.discodex/config.toml`의 Discord token 값은 비어 있어 doctor가 GET 검사를 생략했다. 실제 Discord 검사는 이 프로젝트 설정을 채운 뒤 수행한다. 합성 입력에는 전용 App Server 세션을 사용한다.

## 2026-11-16 — Rust App Server 브릿지로 소스 전환

- `src/app_tools.rs`, `src/history.rs`와 기존 Desktop 백엔드 시험 스크립트·증거·텍스트 fixture를 제거했다. 도구 정책상 미디어 PNG fixture 하나는 남았다. 기존 Discord 명령·Gateway 흐름을 App Server bridge에 연결했다.
- Rust CLI를 `init`, 읽기 전용 `doctor`, `run`으로 재구성했다. `.discodex/config.toml`과 SQLite 상태 저장, 네이티브 daemon 발견·공식 proxy WebSocket 연결, 요청 UUID와 실제 입력/턴 ID 추적 및 결과 outbox를 구현했다.
 - 설정 예시를 schema v2로 바꾸고 README·요구사항을 구현/검증 상태에 맞췄다. Windows 테스트·lint·release 후보 빌드가 통과했다.
 - 새 release 후보 doctor는 daemon `0.169.0`의 proxy·계정·프로젝트 세션 7개를 읽기 전용으로 확인하고 proxy 종료 후에도 daemon이 실행 중임을 확인했다. schema SHA-256과 후보 실행 파일 hash는 `.discodex/evidence/<run_id>/`에 기록한다.
 - Discord token이 설정되지 않아 Discord GET 및 실제 입력·steer·파일 왕복·재시작 복구는 미검증이다. 이전 Desktop 시험 기록은 새 코드의 근거로 사용하지 않는다.

## 2026-11-16 — App Server 대상으로 전환 계획 재작성

- 사용자 지시에 따라 [GOAL.md](../GOAL.md)를 0바이트로 비우고 기존 프로젝트를 첫 커밋 `1dec49a`에 보존했다. 이 저장소의 Git 작성자는 연결된 GitHub 계정에서 확인해 로컬 설정에만 기록했다.
- 구 Desktop 백엔드의 코드·계획·요구·실증 자료를 제거하고 App Server 백엔드를 새로 작성하기로 했다. 기존 Discord 전송·허용 목록·여섯 명령·파일 발신은 재사용한다.
- 사용자가 로컬 데몬의 존재를 알려 주었다. 읽기 전용 `daemon version`으로 공유 데몬과 네이티브 패키지 `0.169.0`, 제어 소켓을 확인했다. 브릿지는 기존 데몬에 연결하며 daemon lifecycle을 관리하지 않는다.
- 공식 proxy는 raw 바이트 터널이다. HTTP WebSocket Upgrade 뒤 RPC를 교환해야 한다. JSONL을 바로 보낸 최초 조사 시도는 잘못된 프레이밍이었고 데몬 장애로 해석하지 않는다.
- 올바른 프레이밍으로 WebSocket·initialize/initialized·account/read·프로젝트 thread/list를 통과했다. 세션 생성·재개·작업 입력·Discord 발신은 수행하지 않았다. [읽기 전용 기록](../.discodex/evidence/planning-daemon-readonly.json)
- 브릿지의 설정·DB·로그·캐시·운영 증거는 프로젝트의 `./.discodex`에 모은다. 기존 공유 데몬의 인증·원본 세션·패키지는 현재 저장소를 참조한다.
- [새 구현 지시서](../GOAL.md)에 삭제 목록·Rust 모듈·WebSocket 연결·입력 식별자·같은 턴 steer·복구·운영 경로·단계별 관문을 작성했다. 현재 작업 범위는 기준 커밋과 새 계획 작성까지이며 소스 삭제·재작성은 아직 시작하지 않았다.
## 2026-11-18 — 대화별 프로젝트·진행 응답 검증

- 대화별 프로젝트/세션 분리, 세션 미선택 시 자동 세션 생성, App Server 요약 전달, 기존 진행 메시지 수정형 최종 답변을 구현했다. Windows 테스트 66개와 CLI 통합 검사 1개, fmt·Clippy, fast-release 빌드 및 읽기 전용 doctor가 통과했다.
- 이번 재검증에서 Windows 테스트 66개와 CLI 통합 1개, fmt·Clippy, fast-release 빌드가 다시 통과했다. 새 바이너리 SHA-256은 `c4533c234dc345c03373f175d500ca6a88c7caf38c0bf2c0b33daf9e1523f19c`이다. 이 바이너리로 doctor는 실행하지 않았다. 중앙 설정 파일의 수정 시각이 토큰 노출보다 이전이어서 Discord 요청을 보내지 않았다.
- DM의 `X` 왕복은 선택 세션이 이미 있던 상태에서 실행됐다. 진행 메시지를 최종 답변으로 수정한 것은 확인했지만, 자동 세션 경로의 증거로 쓰지 않는다. R2 요청도 선택 세션에서 진행됐고 브리지 중지 전 완료되지 않았다. 세션 미선택 동작은 미검증이다.
- R2 진행 중 App Server 요약 텍스트가 오지 않아 일반 단계 안내만 표시됐다. 내부 추론 전문을 보내지 않으며, App Server가 제공하는 요약이 있을 때만 중간 요약으로 보여 준다.
- 진단 과정에서 설정 파일 전체를 출력해 Discord 봇 토큰이 도구 출력에 노출됐다. 값은 이 기록에 복사하지 않았다. 실행 중인 브리지를 중지했으며, 사용자가 Developer Portal에서 토큰을 재생성하고 중앙 설정을 갱신한 뒤 실제 Discord 검증을 이어간다.
- UI 입력 중 확인 문구가 중복되어 잘못된 사용자 메시지 한 건이 전송됐다. 메시지 ID는 `1572302999387115611`이며 합성 marker 결과에는 포함하지 않는다. 입력창의 미전송 초안은 지웠다.
- [검증 증거](https://n-files.m00n.pro/AppData/Local/discodex/evidence/ff275e98-6821-4868-a91c-c91df5b7c1e2/followup-verification.json)는 Discord 왕복 상태를 `interrupted`, 세션 미선택 확인을 `not_verified`로 기록한다.

## 2026-11-19 — App Server RPC 오류 상세 로그

- JSON-RPC 오류의 method·code·분류와 `error.message`를 중앙 일별 로그에 저장하도록 변경했다. 메시지는 제어 문자를 정리하고 1,024자로 제한한다. 전체 RPC·params·사용자 본문은 기록하지 않고 Discord에는 상세 오류를 노출하지 않는다.
- Windows fmt·check·Clippy와 fast-release 빌드가 통과했다. 바이너리 테스트는 실행하지 않았다. 후보 doctor의 App Server `0.169.0`, 계정·세션 조회, 공유 daemon 생존, Discord GET 검사가 통과했다.
- 실행 중 브릿지를 PID `18764`에서 `16072`로 교체했다. 새 SHA-256은 `8E41016AF1F0DF38E66105506F9910877F722D8714CC7F4C2D948CD9A964FD7A`, proxy PID는 `4508`이다. 이전 실행 파일을 `target/bridge-backup-20261119/discodex-before-rpc-error-logging.exe`에 보존했다. 공유 App Server daemon은 변경하지 않았다.
- 시작 복구 중 App Server가 일부 `thread/resume` 요청에 `no rollout found for thread id`, `thread/turns/list` 요청에 첫 사용자 메시지 전에는 아직 materialized되지 않았다고 응답했다. 새 로그에서 두 응답이 확인됐다. 이는 RPC/세션 상태 응답으로 네트워크 timeout이 아니다. [배포 증거](https://n-files.m00n.pro/AppData/Local/discodex/evidence/rpc-error-logging-rollout-2026-11-19.json)

## 2026-11-19 — 세션 재개와 복구 처리 수정

- 빈 세션의 `thread/resume`이 `no rollout found`로 거절되면 `thread/read`를 다시 요구하지 않고 첫 `turn/start`를 진행하도록 했다. `thread/read`의 `thread not loaded`는 프로젝트 한정 `thread/list`로 소속을 확인한 후 재개한다.
- 재시작 복구에서 입력 ID를 찾지 못하거나 세션이 프로젝트 목록에 없으면 `needs_attention`으로 남기고 자동 재전송하지 않는다. 일시적인 project/read API 오류는 요청 상태를 변경하지 않는다.
- 중간 배포가 `thread/read` 오류를 프로젝트 불일치로 잘못 취급해 상태를 바꾼 3건을 정확한 오류·시각 조건으로 `uncertain` 복원한 뒤 새 코드로 재확인했다. 현재 기록된 프로젝트에서 세션을 찾을 수 없어 세 건 모두 `needs_attention`이며 입력은 재전송하지 않았다.
- Windows fmt·check·Clippy, fast-release 빌드, App Server `0.169.0`·계정·세션 조회·공유 daemon 생존·Discord GET doctor 검사가 통과했다. binary 테스트와 실제 Discord 입력 왕복은 하지 않았다.
- 최종 브릿지는 SHA-256 `0BCCF8DA829E42BD6B57502884D3EF96F1E2FBA36A3454AA14A889B634767BB7`, PID `14096`, proxy PID `7116`으로 실행 중이다. 앞선 실행 파일은 `target/bridge-backup-20261119/discodex-before-final-rpc-log-fix.exe`에 보관했다. [최종 배포 증거](https://n-files.m00n.pro/AppData/Local/discodex/evidence/thread-recovery-fix-rollout-2026-11-19.json)
