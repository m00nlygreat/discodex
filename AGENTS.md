# 에이전트 메모

## 위키 관리

- 위키는 프로젝트와 함께 관리하는 모든 문서를 대상으로 하며, 이름·형식·위치는 프로젝트 구조와 사용자 요청에 맞게 관리한다.
- 위키 문서는 한국어로 짧고 명확하게 작성한다. 기본 형식은 Markdown(.md)이며 CSV는 사용자 요청이 있을 때만 사용한다.
- 프로젝트 문서 참조에는 프로젝트 기준 상대 경로의 Markdown 링크를 사용한다.
- [wiki/LOG.md](wiki/LOG.md)에는 중대 결정·새 사실·방향 변경을 시간순으로 남긴다.
- [wiki/REQUIREMENT.md](wiki/REQUIREMENT.md)는 현재 요구사항, [wiki/TERMS.md](wiki/TERMS.md)는 용어·명명 기준·Discord 표시명의 유지본이다.
- [GOAL.md](GOAL.md)는 Codex App Server 대상 Rust 브릿지 구현 지시서다. 구현 순서·기본 동작·관문을 따르고 계약을 바꾸면 요구사항·용어·로그와 함께 갱신한다.
- [README.md](README.md)에는 현재 구현·운영 상태를 적는다. 계획과 구현 완료를 구분한다.
- 사용자 원본 자료 폴더는 요청 없이 수정하지 않는다.

## 구현과 운영

- 현재 목표는 기존 Discord 연결부를 살리고 로컬의 기존 App Server 데몬을 사용하는 백엔드를 새로 구현하는 것이다. 구 백엔드는 기준 커밋 `1dec49a`에 있으며 호환 모드로 유지하지 않는다.
- 브릿지는 Rust로 빌드한다. 설치된 네이티브 `codex.exe`와 실행 중인 데몬은 운영 의존성이다. Node·Python을 런타임 의존성으로 추가하지 않는다.
- 데몬의 발견은 읽기 전용 `app-server daemon version`, 접속은 공식 `app-server proxy --sock`를 사용한다. proxy는 WebSocket 바이트 터널이므로 JSONL을 바로 쓰지 않는다.
- 데몬 시작·중단·재시작·설치·업데이트·로그인과 전역 정책 변경을 브릿지 동작에 넣지 않는다. 공유 데몬의 원본 저장소를 이동·복제하거나 내부 DB·JSONL로 관찰하지 않는다.
- 중앙 설정·SQLite·로그·캐시·진단·운영 증거는 [운영 데이터 규칙](GOAL.md#8-중앙-설정과-운영-데이터)에 따라 `%LOCALAPPDATA%\discodex`에 둔다. 필수 `schema_version = 3` 설정에 절대 경로 `default_project_root`를 둔다. 환경 변수는 Windows가 제공하는 `%LOCALAPPDATA%`만 사용하며 사용자 설정용 변수를 추가하지 않는다.
- `init`, `doctor`, `run`은 현재 디렉터리와 무관하며 `--project` 옵션은 없다. `init`은 중앙 설정만 생성하고, doctor는 경로를 만들거나 파일을 쓰지 않는다. 기존 프로젝트의 `.discodex`는 그대로 보존하고 새 데이터 폴더로 가져오지 않는다.
- 각 Discord 대화는 중앙 기본 프로젝트를 사용하거나 `/project set`으로 다른 절대 경로를 선택한다. `/project reset`은 기본 경로로 되돌린다. 프로젝트가 실제로 바뀌면 해당 대화의 선택 세션을 지운다. 요청과 파일은 접수 당시 프로젝트·목적지를 보존한다.
- 서버 채널의 `/project` 변경은 Discord Administrator, DM은 기존 허용 사용자 목록으로 제한한다. 아직 없는 폴더는 비공개 확인 버튼을 눌러야 만들며 확인 전 파일 시스템과 선택을 변경하지 않는다. 버튼은 사용자·권한·10분 만료·봇 재시작 여부·프로젝트 변경 번호를 확인한다.
- `/sessions`, `/use`, `/send`는 현재 대화 프로젝트의 세션만 취급한다. 프로젝트 변경 전에 열린 모달이나 확인 버튼은 거절한다. 모델·추론 깊이 기본값은 봇 전체 설정이며 세션별 설정이 우선한다.
- 작업 후 검증은 필요한 `cargo check`, 테스트, fmt, Clippy를 사용한다. 검증을 위해 실행 파일 빌드가 필요하면 `cargo build --profile fast-release --locked --target x86_64-pc-windows-msvc`를 기본으로 사용한다.
- `cargo build --release --locked --target x86_64-pc-windows-msvc`와 같은 최적화 release 빌드는 사용자가 명시적으로 요청한 경우에만 수행한다.
- 세션 목록과 선택 화면에는 세션 ID 대신 preview 또는 title을 표시한다.
- 상태 반응 집합이 바뀔 때는 집합에서 빠지는 기존 봇 반응을 모두 먼저 삭제한 뒤 새 반응을 추가한다.
- 완료 답변이 기존 Markdown 파일 경로를 언급하면 해당 파일을 guild 작업 스레드에만 첨부한다. 부모 채널에는 첨부하지 않고 DM은 무시한다.
- 구 App Tools IPC·앱 번들 MCP·호출자 thread/host 문맥·앱 이력 polling 코드는 [삭제 목록](GOAL.md#3-기존-구현-제거와-discord-재사용-범위)에 따라 제거한다.

## 연동 검증

- 실제 데몬과 같은 버전에서 생성한 JSON Schema를 필드·열거형의 기준으로 삼는다. upstream `main`과 실행 버전의 기능을 혼용하지 않는다.
- [단계별 관문](GOAL.md#9-구현-순서와-단계별-통과-기준)을 새 Rust 코드로 통과한다. 과거 백엔드 증거나 계획 작성 중의 조사 스크립트를 새 구현 통과로 표시하지 않는다.
- 실제 입력·파일·Discord 발신 시험은 사용자가 지정·허용한 전용 테스트 세션과 채널/DM에 합성 자료로 수행한다. 운영 누적 증거는 `%LOCALAPPDATA%\discodex\evidence`에 두고 결정적 fixture만 테스트 소스와 함께 관리한다.
- 읽기 전용 doctor는 데몬·Discord에 쓰기를 하지 않는다. 세션 생성·재개·작업 입력·명령 등록·메시지 발신을 doctor에 섞지 않는다.
- 입력·턴·목적지의 귀속은 `clientUserMessageId`와 실제 입력/턴 식별자로 확인한다. 본문 일치로 추정하거나 불확정 요청을 자동 재전송하지 않는다.
- 현재 제품 범위는 Full Access와 steer다. 승인 UI·사용자 중단 명령·구조화 질문 UI는 지원 완료로 표시하지 않는다.
