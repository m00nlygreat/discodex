---
role: "프로젝트 용어, 명명 기준, GUI 표시명의 유지본"
usage: "용어가 혼동되거나 GUI 표시명이 결정될 때 갱신한다. 당연한 일반 명사는 넣지 않고, 내부 명칭과 화면 표시명이 다르거나 주의가 필요한 표현만 남긴다."
---

# 용어

기준일: 2026-11-18. 현재 백엔드는 로컬 Codex App Server 데몬이며, 서버 대화는 턴별 Discord 작업 스레드를 사용한다. 구현 계약은 [GOAL.md](../GOAL.md)를 따른다.

| 내부 명칭 | Discord 표시명 | 의미와 구분 |
| --- | --- | --- |
| discodex / bridge | 브릿지 | Discord와 App Server를 연결하는 Rust 프로그램. |
| App Server daemon | App Server | 이미 실행 중인 공유 Codex 서버. 브릿지와 수명이 다르다. |
| `app-server proxy` | 별도 표시 없음 | stdio와 제어 소켓 사이의 바이트 터널. JSONL 변환기가 아니며 WebSocket Upgrade·프레임이 필요하다. |
| `default_project_root` | 기본 프로젝트 | 중앙 설정에서 지정하는 절대 경로. 대화가 별도 프로젝트를 지정하지 않았을 때 사용한다. |
| project root | 프로젝트 | 한 Discord 대화가 현재 선택한 작업 루트. |
| `%LOCALAPPDATA%\discodex` | 중앙 운영 폴더 | 봇의 설정·상태·로그·첨부 캐시·진단·운영 증거 루트. 기존 프로젝트의 `.discodex`와 구분한다. |
| project version | 프로젝트 변경 번호 | 대화의 프로젝트가 바뀔 때 증가한다. 이전 번호로 열린 모달·확인 버튼을 거절하는 데 쓴다. |
| daemon home | 별도 표시 없음 | 공유 데몬의 기존 인증·원본 세션·관리 자료 저장소. 운영 폴더와 구분한다. |
| backend identity | 별도 표시 없음 | 설정한 daemon home·제어 소켓을 구별하는 영속 키. 다른 데몬의 thread ID를 혼용하지 않는다. |
| connection generation | 연결 세대 | 재접속마다 바뀌는 연결 식별자. RPC 응답·pending 요청의 수명을 구분한다. |
| thread / `thread.id` | 세션 / 세션 ID | App Server의 대화 단위. Discord에는 title·preview를 표시하고 ID는 선택값으로만 사용한다. 목록 밖 세션도 title·preview로 찾으며, ID 직접 입력은 보조 경로다. |
| `thread.sessionId` | 기본 표시 없음 | 서버가 제공하는 session tree 식별자. 세션 선택용 `thread.id`와 대체하지 않는다. |
| turn / `turn.id` | 턴 | 하나의 실행 단위. 여러 추가 입력이 같은 턴에 속할 수 있다. |
| conversation | 대화 | 실제 Discord channel ID와 종류로 구별하는 서버 채널·스레드·DM. |
| turn owner | 사용 중인 대화 | 활성 턴의 결과를 받을 Discord 대화. 기본 세션 선택과 별도로 고정한다. |
| request UUID | 요청 ID | Discord 입력 하나를 영속 추적하는 브릿지 ID. 같은 이벤트를 다시 받아도 새로 만들지 않는다. |
| `clientUserMessageId` | 기본 표시 없음 | App Server 입력에 보내는 브릿지 요청 UUID. 서버 멱등성 보장과는 별개다. |
| Discord 작업 스레드 | 작업 스레드 | 턴의 첫 commentary가 올라간 답변 메시지에 여는 Discord 공개 스레드. App Server 세션과 턴 연결은 부모 채널의 현재 선택과 별개로 유지한다. |
| actual input channel | 입력 채널 | 요청을 실제로 받은 Discord 채널 ID. 작업 스레드 입력은 부모 답변 채널과 구별해 저장한다. |
| queued request | 대기 요청 | 같은 Discord 대화가 소유한 활성 턴이 끝날 때까지 접수 순서대로 기다리는 서버 채널 입력 또는 `/send`. 프로젝트·세션·목적지·첨부·설정은 접수 시점 값으로 보존한다. |
| userMessage `clientId` / item `id` | 기본 표시 없음 | 실제 입력과 요청의 대응, 서버 이력 항목의 ID. 서로 구분해 저장한다. |
| RPC ID | 기본 표시 없음 | 연결 안의 명령·응답을 짝짓는 ID. 턴 ID나 요청 UUID와 구분한다. |
| steer / `turn/steer` | 실행 중 추가 입력 | `expectedTurnId`를 확인하고 현재 턴에 입력을 더하는 동작. 새 턴 대기열과 구분한다. |
| commentary | 작업 진행 문장 | `phase=commentary`인 완료 agentMessage. 같은 item의 delta를 모아 완성된 본문을 만든다. |
| 진행 업데이트 | 실제 commentary 본문 | App Server가 제공하고 브릿지가 정확한 thread/turn/item에 연결한 사용자 표시 본문. 서버에서는 commentary마다 작업 스레드에 새 메시지로 순서대로 게시한다. 분석·계획·도구 payload·단계 추정 문구는 제외한다. |
| 채널 답변 메시지 | 턴별 최종 답변 메시지 | 서버에서는 첫 commentary를 게시하고 작업 스레드를 여는 부모 메시지. 최종 답변 첫 조각으로 갱신하며 전체 답변 조각은 부모 채널과 작업 스레드 양쪽에 게시한다. DM은 진행 메시지 본문을 최종 답변으로 갱신하며 성공 상태 문구로 덮지 않는다. |
| 상태 반응 | 👋 · 👨‍💻 · 🧠 · ✍️ · ✔ · ⚠️ | 일반 메시지 원본에 붙이는 봇 반응. 👋 접수, 👨‍💻 턴 진행, 🧠 도구 사용, ✍️ 답변 작성, ✔ 전달 완료, ⚠️ 실패·중단·확인을 표시한다. 진행 중에는 👨‍💻가 유지되고 세부 반응을 함께 붙인다. 상태가 바뀌면 빠지는 반응을 먼저 삭제한 뒤 새 반응을 추가한다. |
| delivery outbox | 최종 결과 전달 | 원래 목적지와 조각 순서를 저장한 Discord 발신 목록. guild 작업 스레드가 있으면 최종 답변 조각을 부모 채널과 작업 스레드 양쪽에 보내고, DM은 진행 메시지에 답변을 남긴다. |
| 자동 Markdown 첨부 | 작업 스레드 파일 | 완료 답변에서 경로가 언급된 기존 `.md` 파일(최대 10개)을 guild 작업 스레드의 최종 답변에 붙이는 동작. 부모 채널과 DM에는 적용하지 않는다. |
| `uncertain` | 확인 필요 | 외부 전송의 접수·전달 여부가 모호한 상태. 자동 재전송하지 않는다. |
| `reasoning_effort` / `effort` | 추론 깊이 | 세션 옵션이 봇 전체 설정을 덮고, 봇 설정이 daemon 기본값을 덮는다. 새 `turn/start`에 전달하며 활성 턴의 steer는 바꾸지 않는다. `default`는 상위 기본값으로 되돌린다. |
| `/project set` | 프로젝트 변경 모달 | 절대 경로를 받는다. 없는 디렉터리는 사용자 확인 뒤 생성한다. |
| `/project reset` | 기본 프로젝트 복귀 | 해당 대화를 중앙 기본 프로젝트로 되돌린다. |
| project confirmation | 폴더 생성 확인 | 없는 경로를 만들기 전 요청한 사용자에게 표시하는 10분 유효 버튼. 재시작·프로젝트 변경 뒤 무효다. |
| test conversation | 전용 테스트 대화 | 사용자가 합성 입력·파일 시험용으로 지정한 Discord 채널 또는 DM. 실제 Discord 쓰기는 지정된 대화에서만 한다. |
| `needs_attention` | 처리 필요 | 지원하지 않는 사용자 입력·승인 요구 등 현재 흐름만으로 진행할 수 없는 상태. |
| reconnecting | 연결 복구 중 | 데몬과 연결을 다시 맺고 영속 요청·실제 턴을 동기화하는 상태. |

Discord 명령은 `/project`, `/sessions`, `/use`, `/new`, `/send`, `/status`, `/file`을 제공한다. 서버 채널의 일반 입력·첨부와 `/send`는 같은 대화의 작업 중 대기시키고, DM 입력은 기존대로 steer한다. 작업 스레드는 정확한 활성 턴만 steer하며 종료 뒤 입력은 무시한다. 문서에서 세션·턴·입력 item·RPC를 같은 의미로 쓰지 않는다.
