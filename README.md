# discodex

이미 실행 중인 로컬 Codex App Server daemon을 Discord에 연결하는 Windows x86_64 Rust 브릿지입니다. 기존 Discord Gateway를 유지하고 App Server 공식 `app-server proxy --sock`에 WebSocket으로 연결합니다. 브릿지는 공유 daemon을 시작·중지·설치·업데이트·로그인하지 않습니다.

## Discord 작업 응답

허용된 서버 텍스트·공지 채널은 턴에서 첫 완료 `phase=commentary`를 받으면 채널에 답변 메시지를 게시하고 그 메시지에 공개 작업 스레드를 엽니다. 스레드 제목은 첫 commentary를 짧게 줄여 사용하고 보관 시점은 Discord 기본값을 따릅니다. 첫 commentary는 채널과 스레드에 각각 한 번 게시하고, 이후 commentary는 스레드에 게시합니다. 최종 답변은 모든 조각을 원래 채널과 작업 스레드 양쪽에 게시하며, 첫 채널 답변 메시지는 첫 답변 조각으로 바꿉니다. 최종 답변에서 기존 `.md` 파일 경로를 언급하면 해당 파일은 첫 최종 답변과 함께 작업 스레드에만 첨부합니다(최대 10개). 스레드를 만들거나 확인하지 못하면 최종 답변을 원래 채널에 한 번 게시합니다. commentary가 없는 턴은 최종 답변을 바로 채널에 게시합니다.

DM은 기존 단일 메시지 방식으로 진행과 최종 답변을 갱신합니다. 활성 턴 중 같은 DM의 새 입력은 그 턴으로 steer합니다. 서버 채널의 일반 메시지·첨부와 `/send`는 같은 대화가 소유한 턴이 실행 중이면 접수 순서대로 대기합니다. 일반 메시지에는 접수 즉시 `👋`를 붙이고, 대기 중에는 이를 유지하다 턴이 시작되면 진행 반응으로 바꿉니다. `/send`에는 비공개 대기 안내를 표시합니다. 작업 스레드에 들어온 메시지·첨부는 연결된 App Server 세션의 해당 활성 턴으로만 steer하며, 턴이 끝난 작업 스레드 입력은 조용히 무시합니다. 다른 Discord 대화나 Codex 앱이 세션을 사용 중이면 실행하지 않고 사용 중 안내를 표시합니다. `/new`는 별도 세션을 시작합니다.

대기 요청은 접수 당시 프로젝트·세션·채널·첨부를 보존합니다. `/send`의 모델·추론 깊이는 요청이 실행될 때 적용됩니다. 이전 답변 조각과 채널 상태 편집을 기록한 뒤 세션 유휴 상태를 확인하고 다음 요청 하나를 시작합니다. Discord 전달 실패가 기록된 경우에도 대기열은 이어집니다. 결과가 불확정인 외부 입력·발신은 자동 재전송하지 않습니다.

일반 메시지 상태 반응은 `👋` 최초 요청 접수, `👨‍💻` 턴 진행 중 항상 유지, `🧠` 도구 사용 중 `👨‍💻`에 추가, `✍️` 답변 작성 중 `🧠`에 추가, `✔` 완료 전달, `⚠️` 실패·중단·확인 필요를 나타냅니다. 상태가 바뀌면 현재 집합에서 빠지는 반응을 먼저 삭제하고 새 반응을 추가합니다. 분석·계획·도구 payload는 표시하지 않고 실제 완료 commentary만 사용합니다.

## 설정과 실행

설정·SQLite·로그·첨부 캐시·진단 자료는 `%LOCALAPPDATA%\discodex\`에 둡니다. 필수 `default_project_root`는 기본 프로젝트의 절대 경로입니다. 프로젝트에 이미 있는 `.discodex` 자료는 그대로 보존합니다.

1. `x86_64-pc-windows-msvc` 대상으로 `discodex.exe`를 빌드합니다.
2. `discodex init --default-project-root <절대 경로>`로 중앙 설정을 만듭니다. 기존 설정은 덮어쓰지 않습니다.
3. `%LOCALAPPDATA%\discodex\config.toml`에 Discord 토큰과 허용 채널·DM ID를 설정합니다. `app_server.model` 및 `app_server.reasoning_effort`는 봇 기본값이며 세션별 값이 우선합니다.
4. `discodex doctor`로 읽기 전용 검사를 합니다. 서버 채널은 텍스트·공지 유형과 메시지 보기·보내기·공개 스레드 생성·스레드 메시지 전송 권한을 확인합니다.
5. `discodex run`으로 브릿지를 실행합니다. 실행 위치는 설정이나 프로젝트 선택에 영향을 주지 않습니다.

`/project set`·`/project reset`은 대화의 프로젝트를 관리합니다. 서버에서는 Administrator, DM에서는 허용 사용자만 사용할 수 있습니다. 존재하지 않는 폴더는 비공개 확인 후 생성합니다. 프로젝트가 실제로 바뀌면 선택 세션을 비웁니다.

`/sessions`, `/use`, `/new`, `/send`, `/file`, `/status`가 제공됩니다. 세션 선택 화면에는 ID 대신 title과 preview를 표시합니다. `/sessions`의 그 외 기능과 요구사항은 [wiki/REQUIREMENT.md](wiki/REQUIREMENT.md), 용어는 [wiki/TERMS.md](wiki/TERMS.md), 결정과 검증 이력은 [wiki/LOG.md](wiki/LOG.md), 구현 계약과 단계별 기록은 [GOAL.md](GOAL.md)를 참고하세요.

SQLite schema v6는 턴별 답변·작업 스레드 연결, 실제 입력 채널, 요청 대기 순번, 접수 당시 프로젝트·첨부·설정값과 작업 스레드 최종 답변의 Markdown 첨부 경로를 보존합니다. 재시작 뒤 준비 단계 대기 요청을 복구하고, 입력 또는 Discord 게시가 시작된 뒤 결과가 불확정이면 중복 전송을 피합니다.

## 검증과 사용 가능 상태

2026-11-18 당시 소스의 Windows fmt·check·Clippy와 전체 binary test(88개 통과, live 전용 8개 제외), `fast-release` 빌드가 통과했습니다. mock Discord multipart 요청에서 Markdown 파일이 스레드 응답에만 포함되는 것을 검증했으며, 실제 Discord 자동 첨부 왕복은 아직 하지 않았습니다. 당시 바이너리 SHA-256은 `38E053BD6361798751D4959D7568C699BABBA20E0AE50B648219BA6A340E68DF`였습니다.

2026-11-19 App Server RPC 거절의 `error.message`를 제어 문자 정리 및 1,024자 제한 후 중앙 일별 로그에 저장합니다. 전체 RPC 프레임·params와 사용자 본문은 기록하지 않으며 상세 오류는 Discord에 보내지 않습니다. 초기 배포 로그에서 빈 rollout 오류를 확인한 뒤 세션 재개·복구 처리를 추가했습니다. `thread/read`의 not-loaded 응답은 프로젝트 한정 `thread/list`로 확인하고, 빈 세션의 resume 거절은 첫 turn을 막지 않습니다. 불확정 복구 요청은 `needs_attention`에 남기고 자동 재전송하지 않습니다.

최종 Windows fmt·check·Clippy와 fast-release 빌드, App Server 0.169.0 및 Discord GET doctor 검사가 통과했습니다. binary 테스트와 실제 Discord 입력 왕복은 실행하지 않았습니다. 현재 바이너리 SHA-256은 `0BCCF8DA829E42BD6B57502884D3EF96F1E2FBA36A3454AA14A889B634767BB7`, PID `14096`, proxy PID `7116`입니다. 중간 배포가 잘못 분류했던 세 복구 요청은 재확인 후 `needs_attention`으로 남겼고 자동 재전송하지 않았습니다. [로그·최종 배포 증거](https://n-files.m00n.pro/AppData/Local/discodex/logs/discodex.log.2026-11-19) · [증거 JSON](https://n-files.m00n.pro/AppData/Local/discodex/evidence/thread-recovery-fix-rollout-2026-11-19.json)
