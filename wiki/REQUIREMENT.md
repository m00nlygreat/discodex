---
role: "현재 요구사항 요약의 유지본"
usage: "요구사항을 정리하거나 갱신할 때 함께 관리한다. 원본 자료를 그대로 복사하지 말고 현재 합의된 요구사항을 짧게 요약한다."
---

# 요구사항 요약

기준일: 2026-11-14. 기존 세션의 메시지 송수신·맥락 유지·실행 중 추가 입력의 같은 턴 steer를 실증했다. Rust는 App Tools history cursor를 따라 비보관 Codex 세션 전체를 읽으며 `/sessions`에서 프로젝트별 페이지를 표시한다. 사용자는 연결 세션을 Full Access로 운영하고 승인 응답·실제 작업 중단은 지원 범위에서 제외하기로 했다. release Gateway 접속·`MESSAGE_CONTENT` Identify·slash 명령 등록, 허용 채널과 등록 DM의 텍스트 왕복, `/new` 생성, TXT·PNG 입력을 통과했다. 사용자가 현재 실행 후보의 Discord `/file` 첨부에서 합성 marker `DISCODEX-RESULT-OK`를 확인했고, 현재 봇 메뉴와 일반 메시지 왕복도 잘 된다고 확인했다. 다음 후보의 전체 기본/probe 자동 검사와 read-only doctor가 통과했으며, doctor는 앱·Discord 메시지를 보내지 않았다. 새 세션 Full Access 확인과 전체 장애 조합의 실연결 시험도 남아 있다. `/file` 요청 중복·재시작 상태 분류는 기본/probe 테스트로 확인했다.

구현 언어는 Rust, 배포 목표는 단일 실행 파일이다. 단계와 통과 기준은 [구현 지시서](../GOAL.md)를 따른다. Rust 직접 IPC의 연결·메시지 왕복·steer·caller idle 뒤 새 Rust 프로세스의 재연결과 echo를 검증했다. ChatGPT Desktop 재시작 뒤 새 pipe를 앱 제공값으로 받아 TOML을 갱신했고 release doctor가 57개 도구와 실제 caller 읽기를 통과했다. 관문 A는 통과했다. Desktop 프로젝트 등록 후 release doctor에서 설정 루트가 정확히 일치하는 것을 확인했다. 최신 수정 release에서 `/new` 생성 세 건과 새 세션의 후속 일반 메시지 전달을 실제 왕복했다.

## 1. 제품 목표

- discodex는 특정 프로젝트 폴더를 대상으로 운영 중인 ChatGPT Desktop 앱의 Codex 세션과 디스코드를 연결하는 메시지 브릿지다.
- 사용자는 디스코드에서 메시지로 프로젝트의 작업을 요청하고 진행 상황과 결과를 받는다. 작업 중 추가 메시지는 같은 세션의 실행 중인 턴에 steer로 전달해 방향을 수정한다.
- Claw처럼 메신저에서 작업을 요청하는 사용성을 지향한다. 가볍게 실행하고 적은 설정으로 기존 Codex의 작업 맥락을 활용하는 것을 우선한다.

### 연동 제약

- 브릿지의 연동 경로로 Codex App Server를 사용하지 않는다. 서버를 직접 기동·접속하는 방식과 이를 대신 호출하는 CLI 경로도 채택 대상에서 제외한다.
- 실행 중인 ChatGPT Desktop 앱의 동일한 세션에 요청을 추가하고 답변을 가져온다. 실증된 연동 경로는 번들 App Tools MCP의 앱 IPC다. 브릿지가 Codex App Server 명령·RPC를 호출하는 것과 앱이 자체 실행 엔진을 내부에서 사용하는 것을 구분한다.
- 이 문서의 `세션`은 로컬 프로젝트 폴더를 사용하는 Codex 채팅을 뜻한다. ChatGPT 일반 채팅·클라우드 대화와 식별자를 혼용하지 않는다.
- 이력 저장소는 읽기 전용으로 관찰한다. DB·JSONL에 사용자 메시지나 승인 응답을 직접 기록하는 것을 앱에 입력한 것으로 취급하지 않는다.

## 2. 연결 모델과 사용자

| 항목 | 요구사항 |
| --- | --- |
| 봇과 프로젝트 | 봇 하나를 Codex 프로젝트 폴더 하나에 연결한다. |
| 프로젝트와 세션 | 연결한 프로젝트의 기존 세션을 조회·선택·직접 지정하고 새 세션을 만들 수 있다. |
| 디스코드 대화 | 봇과의 DM 및 허용 목록에 등록한 채널에서 사용한다. |
| 채널 사용자 | 허용 채널의 모든 구성원이 사용할 수 있다. DM 사용자 등록 여부를 채널 사용 조건으로 삼지 않는다. |
| DM 사용자 | 등록한 디스코드 사용자만 DM으로 사용할 수 있다. |
| 전달 조건 | 허용된 DM·채널의 일반 메시지 전체를 전달한다. 봇 멘션을 필수로 요구하지 않는다. |
| 결과 수신 범위 | 디스코드에서 요청한 작업의 진행·답변을 해당 요청이 온 대화로 돌려준다. |

프로젝트·세션·디스코드 대화의 의미는 [용어 문서](TERMS.md)를 따른다.

## 3. 기본 사용 흐름

1. 운영자가 봇을 프로젝트 폴더에 연결하고, 허용 채널과 DM 허용 사용자를 등록한다.
2. 사용자는 허용된 대화에서 프로젝트의 세션 목록을 확인한다.
3. 기존 세션을 선택하거나, 요청에 대상 세션을 직접 지정하거나, 새 세션을 만든다.
4. 일반 메시지에 텍스트·이미지·파일을 담아 작업을 요청한다.
5. 봇은 대상 세션과 접수 상태를 알리고, 해당 작업의 진행 상황을 전달한다.
6. 작업 중 방향을 바꾸거나 정보를 보탤 때 추가 메시지를 보내 같은 턴에 반영한다.
7. 최종 답변을 요청이 시작된 디스코드 대화에서 받고, 필요한 로컬 파일은 `/file path`로 명시 요청한다.

## 4. 기능 요구사항

### 4.1. 프로젝트와 세션

- 연결 대상은 실제 Codex 프로젝트 폴더를 기준으로 식별한다. 봇에서 사용할 수 있는 세션은 해당 프로젝트로 범위를 한정한다.
- 기존 세션의 이름과 구분 가능한 식별자를 보여주고, 선택한 세션의 대화 이력과 작업 맥락을 이어간다.
- 디스코드 대화 안에서 기본 대상 세션을 선택할 수 있고, 개별 메시지에서는 대상 세션을 명시할 수 있다.
- 명시한 대상이 있으면 그 요청에는 해당 세션을 적용한다. 기본 대상이 없으면 세션 선택을 안내한다.
- 이름이 같은 세션은 구분해서 선택할 수 있어야 한다.
- 새 세션은 연결한 프로젝트 폴더에 생성하고, ChatGPT Desktop 앱에서도 같은 세션으로 이어갈 수 있어야 한다.
- 요청 접수·진행·추가 입력·최종 답변에는 어느 세션의 작업인지 알 수 있는 표시를 둔다.

### 4.2. 메시지와 첨부파일

- 허용된 DM과 채널에서 받은 일반 메시지를 대상 세션의 사용자 입력으로 전달한다.
- 세션 선택·생성 등의 제어 입력은 해당 동작으로 처리한다.
- 텍스트·이미지·일반 첨부파일을 지원한다. 본문과 첨부파일의 관계, 파일명, 원래 내용을 유지해 Codex가 사용할 수 있게 한다. 로컬 결과 파일은 사용자가 `/file`로 별도 요청할 수 있다.
- Codex의 최종 답변은 텍스트로 받는다. 작업 결과 파일은 사용자가 `/file path`로 명시 요청해 Discord 첨부로 받는다.
- 긴 답변과 코드 블록은 디스코드의 메시지 제한에 맞게 나누어 전달한다.
- `/file`은 브릿지가 처리하는 사용자 slash 명령이다. 상대 경로는 프로젝트 루트 기준, 절대 경로는 지정한 위치에서 해석해 실제 파일을 첨부한다.
- `/file` 요청은 Discord interaction ID로 중복을 막고 발신 상태와 Discord 메시지 ID를 저장한다. 재시작 때 준비 전 요청은 실패, 발신 중 요청은 불확정으로 표시하며 자동 재전송하지 않는다. `/status`에서 최근 파일 전달 상태를 볼 수 있다.
- 최종 답변의 경로·Markdown 링크는 파일 전송 요청으로 해석하지 않는다. 외부 파일 서버 URL을 브릿지 설정에 넣거나 프록시하지 않는다.
- 봇이 보낸 진행·답변 메시지를 다시 작업 요청으로 입력하는 순환을 방지한다.

### 4.3. 진행 상황과 추가 입력

- 최종 답변을 기다리는 동안 요청 접수 여부와 현재 작업 상태를 확인할 수 있어야 한다.
- `/status`는 최근 요청이 지정한 세션의 앱 상태를 표시하고, 최근 요청에 대상 세션이 없으면 대화의 기본 세션 상태를 표시한다. `/send`가 기본 세션을 바꾸지 않는 점을 유지하면서 상태 대상을 분명히 한다.
- 작업 진행 메시지와 최종 답변을 구분해서 전달한다. 세부 표시 방식은 메시지 수와 읽기 편의성을 고려해 정한다.
- 작업 중 추가 메시지는 실행 중인 같은 턴에 steer로 전달한다. 별도 후속 턴의 대기열에 넣는 것을 기본 동작으로 삼지 않는다.
- 한 턴에 여러 디스코드 입력이 연결될 수 있다. 각 입력의 접수 여부와 같은 작업에 반영되었음을 추적한다.
- 완료·실패·앱에서 발생한 중단 상태를 전달한다. 브릿지의 작업 중단 명령은 구현 범위에서 제외한다.
- 디스코드 요청이 연결된 작업을 추적한다. 앱에서만 진행한 별도 작업의 전체 대화를 자동 전송하지 않는다.

### 4.4. 운영 권한

- 연결할 Codex 세션은 앱에서 Full Access로 설정하고, 일반적인 파일·명령 작업이 대화형 승인을 기다리지 않는 운영 상태를 전제로 한다.
- 디스코드의 승인·거절 응답 기능과 실제 작업 중단 기능은 사용자 결정에 따라 지원 범위에서 제외한다.
- Full Access는 연결 대상 세션의 초기 설정이다. 브릿지가 원시 앱 DB를 수정하거나 승인 요청에 자동으로 응답하는 방식으로 구현하지 않는다.
- 예외적으로 승인 대기가 발생하면 상태를 알린다. 해당 앱에서 처리할 수 있도록 하고, 일반 추가 메시지를 승인 응답으로 해석하지 않는다.
- 로컬 파일·명령 권한과 외부 앱·커넥터·MCP 도구의 별도 승인 정책은 구분한다.

### 4.5. 접근 범위와 전달 대상

- 채널 허용 목록과 DM 사용자 허용 목록을 각각 관리한다.
- 허용 채널에서는 모든 구성원이 메시지 요청·세션 선택·생성·추가 입력을 사용할 수 있다. DM에서는 등록한 사용자에게 같은 동작을 허용한다.
- 허용 범위 밖의 메시지는 Codex 작업으로 접수하지 않는다.
- 진행·추가 입력의 접수 상태·답변은 요청이 들어온 원래 디스코드 대화로 전달한다. 기본 세션 변경이 이미 접수한 입력의 대상 세션을 바꾸지 않도록 한다.

## 5. 경량 운영과 설정

- Rust 단일 바이너리로 구현한다. 첫 배포 대상은 ChatGPT Desktop과 같은 PC·계정에서 실행하는 Windows x86_64다. 설정·상태 DB·첨부 캐시·로그는 별도로 생성할 수 있다.
- 운영 시 Node·Python·Codex CLI·별도 MCP 서버 프로세스나 외부 SQLite·OpenSSL DLL 설치를 요구하지 않는다. 기존 실증의 번들 MCP 호출부는 Rust 직접 App Tools IPC 어댑터로 대체하고 실제 연결·수명을 먼저 검증한다.
- 초기 설정은 프로젝트 폴더, 봇 연결 정보, 허용 채널, DM 허용 사용자에 집중한다. 자동 확인할 수 있는 값은 입력 부담을 줄인다.
- 모든 운영 설정은 실행 파일 옆의 `discodex.toml`로 통일한다. 봇 토큰·앱 연결 문맥도 이 파일에서 읽으며 환경변수·`.env`·환경변수 fallback을 사용하지 않는다.
- 상태 DB·첨부 캐시·로그는 설정 파일 옆의 `data` 폴더에 보관한다. `--config`로 다른 설정 파일을 지정할 수 있고, 설정의 상대 경로는 해당 파일이 있는 폴더를 기준으로 한다. 상세 형식과 경로는 [설정과 실행](../GOAL.md#8-설정과-실행)을 따른다.
- 기존 Codex의 로그인과 프로젝트·세션 설정을 활용하는 것을 목표로 한다. 일상적인 메시지 전달에 별도 모델·에이전트 설정을 요구하지 않는다.
- 연결 설정과 선택한 기본 세션을 저장해 재시작 후 이어 쓸 수 있어야 한다.
- 디스코드 또는 Codex 연결 실패, 메시지·파일 전달 실패를 사용자에게 알리고 재연결 상태를 확인할 수 있게 한다.
- 재연결과 재시도 과정에서 같은 요청을 중복 실행하거나 같은 최종 답변을 중복 전송하는 것을 방지한다.
- 초기 명령과 TOML 설정 형식은 [구현 지시서](../GOAL.md)를 따르고, 추가 메뉴·표시명은 구현 시 정한다.

## 6. 완료 기준

- Rust 단일 실행 파일에서 동작하며, 실제 배포 환경에서 별도 개발 런타임·sidecar 없이 실행되는 것을 확인한다. [구현 단계와 완료 판정](../GOAL.md#9-구현-순서와-단계별-통과-기준)도 충족한다.
- App Server를 연동 경로로 사용하지 않고 실행 중인 ChatGPT Desktop의 동일 세션에서 작업을 이어간다.
- 봇 하나가 지정한 프로젝트의 기존 세션을 목록으로 보여주고, 선택·직접 지정·새 세션 생성이 동작한다.
- 디스코드 요청이 ChatGPT Desktop 앱의 같은 세션에 반영되고, 기존 맥락에서 작업을 이어간다.
- 허용 채널의 구성원과 등록된 DM 사용자가 멘션 없이 일반 메시지로 작업을 요청할 수 있다.
- 텍스트·이미지·일반 첨부파일을 Codex로 전달하고 답변을 원래 대화에서 받을 수 있다. 로컬 파일은 사용자가 `/file path`로 명시 요청해 첨부할 수 있으며 Codex 답변의 로컬 경로를 자동 업로드하지 않는다.
- 진행 상태 확인과 작업 중 추가 입력의 steer 반영이 디스코드와 Codex 양쪽에 일치하게 나타난다.
- ChatGPT Desktop 앱에서만 시작한 별도 작업의 대화가 디스코드로 전송되지 않는다.
- 세션 변경 중에도 이미 접수한 요청의 대상 세션·턴·응답 경로가 올바르게 유지된다.
- 허용 범위 밖 입력과 봇 자체 출력으로 작업이 실행되지 않으며, 재연결 후 중복 실행·응답을 방지한다.

## 7. 확인 필요

첫 배포 환경, 대화별 기본 세션 공유, 실행 중 턴의 대화별 소유, 채널 하위 스레드와 메시지 수정·삭제의 처리 기본값은 [구현 지시서](../GOAL.md#5-디스코드-동작-기본값)에 정했다. 아래 항목은 구현 중 실제 환경에서 확인한다.

| 항목 | 확인할 내용 |
| --- | --- |
| Rust 직접 연결 | Node·Python 없이 native App Tools pipe를 읽고 전송·관찰할 수 있는지. 기존 MCP 실증과 별도로 검증한다. |
| 동시 입력과 귀속 | 같은 대화 steer, 다른 대화의 사용 중 턴 접근 제한, 기본 세션 변경의 응답 경로 유지와 턴 종료 경합을 검증한다. |
| 초기 연결과 수명 | 앱이 제공하는 App Tools 연결 정보와 실제 호출자 채팅 메타데이터를 어떻게 전달하고, 앱 재시작 후 갱신할지 |
| 초기 세션 권한 | Full Access와 승인 없는 일반 작업 실행 상태를 앱에서 선행 설정·확인할 절차. 이번 steer 시험은 권한 설정을 바꾸지 않고 수행했다. |
| 채널 종류와 변경 이벤트 | 등록한 실제 메시지 대상 ID만 허용하고, 수정·삭제를 새 입력이나 취소로 처리하지 않는 기본값을 실제 Gateway 이벤트에서 확인한다. |

## 8. 구현 전 기술 확인

### 8.1. 검토 결론

**현재 설치본에서 기존 세션의 메시지 송수신과 실행 중 같은 턴에 steer하는 동작이 확인됐다. Full Access 운영을 전제로 승인 응답·실제 중단 기능은 요구사항에서 제외했다.**

| 동작 | 현재 판단 |
| --- | --- |
| 기존 세션과 프로젝트 찾기 | 독립 Python 프로세스가 번들 MCP를 실행해 현재 Windows 앱의 목록·내용을 읽었다. 앱 클라이언트별 프로젝트 등록부와 호스트 ID를 구분해야 한다. |
| 기존 세션에 메시지 전송·완료 답변 회수 | 승인된 테스트 채팅에서 자동 검증한 텍스트 4건이 통과했다. 원문 보존, 서로 다른 후속 턴, MCP·DB의 최종 답변 일치를 확인했다. |
| 대화 맥락 유지 | 한 요청에서 알려준 임의 기억값을 다음 요청에서 다시 제공하지 않고 회수하는 테스트가 통과했다. |
| 실행 중 steer | inProgress 상태를 확인하고 추가 입력을 보낸 결과, 두 입력이 같은 턴에 기록되고 최종 응답도 수정 지시를 반영했다. |
| 진행·예외 상태 감지 | 완료 전 진행 메시지와 실제 승인 대기를 읽었다. Full Access 운영 중에도 예외 대기가 생기면 상태를 알리는 데 사용한다. |
| 새 세션 생성 | Windows 앱의 프로젝트 없는 테스트 채팅 생성은 통과했다. 현재 프로젝트 폴더는 연결 클라이언트에만 등록되어 있어 그 ID로 Windows 앱에 생성하는 요청은 거부됐다. |
| 작업 중단·승인 응답 | 현재 MCP에 해당 메서드는 없으나 사용자 결정으로 지원 범위에서 제외했다. 기존의 미지원 관측은 기술 이력으로 보존한다. |
| 이미지·일반 파일 | 로컬 경로를 담은 메시지로 PNG 실제 열기·색 판독, 텍스트 읽기, 결과 파일 생성·내용 회수는 통과했다. 앱의 수동 승인이 필요했다. |
| 디스코드 전 구간 | 실제 봇·채널·DM을 연결하지 않았다. 디스코드 첨부 다운로드·결과 업로드 및 사용자·채널 권한은 별도 검증 대상이다. |

검증 범위는 현재 Windows 설치본과 사용자가 승인해 생성한 기존 테스트 세션이다. 다른 앱 버전·OS·임의 외부 프로세스의 자동 초기 연결까지 보장하는 결과는 아니다.

### 8.2. 확인한 근거와 한계

로컬 확인은 현재 설치 환경에서 수행한 읽기 전용 관측이다. 문서·소스 확인은 지원 범위나 코드 의존성을 확인한 것이며, 설치된 앱에서의 실행 성공을 뜻하지 않는다.

| 근거 | 확인 내용 | 구현에 미치는 영향 |
| --- | --- | --- |
| 로컬 앱 | Windows에서 ChatGPT.exe 실행을 확인했다. 설치 패키지는 OpenAI.Codex_26.1106.6628.0, 앱 manifest 버전은 26.1106.51428이다. | 실행 파일의 제품 버전 157.0.8103.51을 앱 릴리스 버전으로 혼용하지 않는다. |
| 앱 호스트 도구 | 번들 server.mjs를 별도 Node 프로세스로 실행해 MCP 초기화·목록·읽기·메시지 전송을 시험했다. Python 클라이언트는 App Tools의 tools/list·tools/call을 사용했다. | 브릿지에서 Codex App Server 명령·thread RPC를 호출하지 않고 앱의 기존 세션에 접근할 수 있다. 앱이 제공한 파이프와 실제 호출자 채팅 메타데이터가 필요하다. |
| 호스트 구분 | 연결 클라이언트의 도구는 Windows 호스트를 remote-control ID로, Windows 앱의 번들 MCP는 같은 세션을 local로 반환했다. 프로젝트 등록 목록도 서로 달랐다. | 호스트·프로젝트 ID는 발급한 앱·연결에 종속된다. 클라이언트에서 얻은 프로젝트 ID를 다른 앱에 그대로 전달하면 실패할 수 있다. |
| 프로젝트 식별 | state_5.sqlite에서 현재 세션의 cwd와 history_mode를 읽었다. 프로젝트가 등록되어 있어도 이 세션의 project_id는 비어 있었다. cwd에는 Windows의 확장 경로 접두사 `\\?\`가 있었다. | 프로젝트 ID만으로 세션을 분류하면 누락될 수 있다. 경로 정규화와 프로젝트 소속 판정을 검증한다. |
| 이력 형식 | 현재 세션은 history_mode=paginated다. thread_history_1.sqlite의 thread_turns와 thread_items에서 내용을 읽었다. | JSONL 파일만 감시하는 설계로 충분하다고 가정하지 않는다. 이력 형식·DB 스키마에 따라 읽기 경로를 구분한다. |
| 최종 답변 식별 | 완료된 턴의 final_agent_item_id와 일치하는 메시지로 이전 최종 답변을 읽었다. 사용자에게 선택지를 묻는 메시지에도 phase=final_answer가 있었다. | phase 값이나 가장 마지막 assistant 메시지만으로 최종 답변을 확정하면 오판할 수 있다. 턴 상태와 최종 메시지 참조를 함께 사용한다. |
| 읽기 비용 | 위 최종 답변 조회의 실행 계획에서 세션·턴·메시지 인덱스 사용을 확인했다. | 전체 DB 반복 탐색은 필요하지 않다. 실제 관찰 주기·자원 사용·동시 읽기 안정성은 추가 측정한다. |
| 설치된 CLI | 앱에 포함된 codex.exe는 0.167.0-alpha.4.1이며 queue --help에 기존 세션 대상 텍스트 대기열 기능이 있다. | 도움말 확인은 메시지 전송이나 App Server 비의존성을 입증하지 않는다. |
| queue 공개 소스 | run_session_queue_command는 start_app_server_for_session_command와 thread/queue/add를 사용한다. --resume을 생략한 기본 경로에도 의존성이 있다. [공개 소스](https://github.com/openai/codex/blob/553c764e8b99fa519e9c6eb9b657875ef0f5e1c1/codex-rs/tui/src/session_queue_commands.rs) | codex queue를 App Server를 쓰지 않는 대안으로 채택하지 않는다. 공개 소스와 설치된 alpha 바이너리의 정확한 대응 관계는 별도 확인 대상이다. |
| 앱 내부 코드 | 설치된 Electron 번들에 앱 IPC와 thread/queue/* 처리 코드가 있다. 번들 App Tools MCP의 파이프 경로는 후속 실증에서 사용했다. | 실증한 App Tools 경로와 임의 내부 IPC를 구분한다. 다른 내부 통신 코드의 존재만으로 외부 연동 지원을 확정하지 않는다. |
| 디버깅 접속 | 실행 중인 ChatGPT.exe의 명령줄에서 --remote-debugging-port·--remote-debugging-pipe를 확인하지 못했다. | 현재 앱에 바로 CDP로 접속할 수 있다고 가정하지 않는다. 설정 변경·재실행 필요 여부도 검증 대상이다. |

1차 검토에서는 이 프로젝트의 현재 세션을 읽기 전용으로 조사했다. 후속 실증에서는 사용자가 명시적으로 승인한 테스트 채팅에 합성 메시지를 보냈으며, 원시 앱 DB·JSONL을 수정하지 않았다. 실제 테스트 결과와 근거 파일은 8.8절을 따른다.

### 8.3. 연동 방식 비교

| 경로 | 입력 | 읽기 | 판단 |
| --- | --- | --- | --- |
| Codex App Server 및 의존 CLI | 제공되는 API가 있음 | 제공되는 API가 있음 | 사용자 제약에 따라 제외. codex queue도 비의존 대안에 포함하지 않는다. |
| 앱 호스트의 채팅 관리 도구 | 독립 클라이언트의 텍스트 전송·맥락 유지 통과 | 목록·내용·페이지네이션·DB 대조 통과 | 현재의 우선 연동 경로다. 기존 앱이 제공한 연결과 정상 호출자 문맥을 사용해야 하며, 승인 응답·실제 중단은 현재 카탈로그에 없다. |
| codex:// 딥링크 | 기존 세션 열기·새 채팅 초안 설정 | 답변 반환 경로 없음 | 앱 위치를 여는 보조 수단. 새 채팅의 prompt도 자동 전송하지 않는다고 공식 문서가 명시한다. [딥링크 문서](https://learn.chatgpt.com/docs/reference/commands#deep-links) |
| 로컬 DB·JSONL 읽기 | 앱 입력 경로가 아님 | 현재 DB의 완료 답변 읽기 성공 | 수신 관찰기의 실증된 후보. 앱 데이터에는 읽기 전용으로 접근하고 별도의 입력 경로와 결합해야 한다. |
| 별도 OS 접근성·UI 자동화 | 기존 창의 세션·입력창·버튼 조작 후보 | 접근성 텍스트·복사 기능 후보 | 미검증. 현재 앱의 접근성 노출, 포커스, 사용자 입력과의 충돌, 잠금·최소화 상태, 승인 UI별 대응을 확인해야 한다. Electron의 접근성 지원만으로 해당 화면의 자동화를 보장하지 않는다. [Electron 문서](https://www.electronjs.org/docs/latest/tutorial/accessibility) |
| 공식 Computer Use | ChatGPT 자체 자동화는 지원 범위 밖 | 같은 제약 적용 | 현재 조사에서 앱 자체를 조작하는 검증 수단으로 사용하지 않았다. 별도 OS 자동화의 가능 여부와 구분한다. [공식 지원 범위](https://learn.chatgpt.com/docs/computer-use#safety-guidance) |
| App Tools 외의 CDP·일반 IPC | 앱 설정·내부 인터페이스에 따라 달라짐 | 동일 | 번들 App Tools 이외의 경로는 채택하지 않았다. 앱 업데이트에 따른 변경과 기동 조건을 별도 확인해야 한다. [Electron 디버깅 설정](https://www.electronjs.org/docs/latest/api/command-line-switches#--remote-debugging-portport) |
| MCP 도구·이벤트·예약 실행 | MCP 도구 추가 자체가 앱의 입력 수신 API를 만드는 것은 아님 | 에이전트가 도구를 호출해 전달 가능 | 공식 MCP Events의 대상은 Work 웹·데스크톱의 Cloud 선택·dots다. 현재 로컬 Codex 세션에 외부 이벤트를 바로 주입할 수 있다는 근거로 쓰지 않는다. 에이전트 상주·주기 호출 방식은 지연과 추가 실행 비용도 검토해야 한다. [MCP Events 문서](https://developers.openai.com/plugins/build/mcp-events) |

실증에 사용한 구성은 **검증 클라이언트 → 번들 App Tools MCP → 기존 앱 세션**, **MCP 읽기·로컬 이력 관찰 → 답변 회수**다. 실행 중 추가 메시지도 같은 경로로 steer할 수 있었다. 메시지 왕복과 steer에는 UI 입력 자동화가 필요하지 않았다. 배포 구현은 Rust 단일 바이너리가 번들의 native IPC 어댑터를 직접 담당하고 Discord와 연결하는 것을 목표로 한다. 이 대체 경로와 장기 실행은 별도 관문을 통과해야 한다.

### 8.4. 선행 검증: 결과에 따라 구현 범위가 달라지는 항목

| ID | 검증할 내용 | 통과 기준 | 현재 상태 |
| --- | --- | --- | --- |
| V01 | App Server 없는 입력 경로 | 기존 실행 중인 앱의 지정 세션에 입력이 나타나 처리된다. 브릿지가 App Server 명령·RPC를 호출하지 않는다. | 현재 설치본·앱 제공 호출 문맥에서 통과. 번들 App Tools MCP 사용 |
| V02 | 동일 세션·프로젝트 확인 | 호스트·세션 ID·정규화된 프로젝트 경로를 식별하고 기존 맥락을 이어간다. | 테스트 세션 ID·경로·맥락 확인. 앱 간 프로젝트 등록 차이와 잘못된 ID의 생성 실패를 재현 |
| V03 | 입력과 턴의 연결 | 디스코드 메시지 ID를 앱의 입력·턴 ID와 연결한다. 같은 본문의 동시 입력과 앱 직접 입력을 구분한다. | 부분 통과: 실제 허용 채널·DM 왕복에서 Bridge 요청·프로젝트 세션·완료 turn·Discord ACK를 대조했다. 최신 소스는 실제 App Tools envelope의 `callId`·caller `turnId`를 호출 전에 저장하고, 관찰한 target input item ID와 turn ID도 복구 때 고정한다. 이 소스를 포함한 release 빌드는 성공했으나 새 바이너리의 DB 기록·왕복은 확인하지 않았다. App Tools ACK에 target input ID가 없어 최초 상관은 cursor 뒤 unique exact prompt match에 의존하며, 일치 항목이 여러 개면 임의 귀속하지 않고 자동 전달을 중지한다. 같은 본문 동시 입력과 앱 직접 입력 경합은 미실행이며 엄밀한 1:1 출처 연결은 입증되지 않았다. [왕복 증거](../tests/evidence/rust-stage-b-release-followup.json), [후보 빌드](../tests/evidence/rust-stage-e-observed-input-persistence.json), [구현](../src/discord.rs) |
| V04 | 최종 답변 회수 | 턴 종료 상태와 최종 메시지 참조로 본문을 읽고 질문·진행과 구분한다. | 새 텍스트 4건·파일 1건의 MCP·DB 대조 통과. 과거 답변의 3페이지 조회도 통과 |
| V05 | 승인 응답 | 사용자 결정으로 범위에서 제외. 일반 작업은 Full Access 운영 전제를 확인하고, 예외 승인 대기는 상태로 알린다. | 과거 승인 대기 감지·수동 승인 관측은 보존 |
| V06 | 실제 작업 중단 | 사용자 결정으로 범위에서 제외. 추가 메시지로 방향을 수정하는 steer를 지원한다. | 중단 메서드 미제공은 현재 범위의 차단 사유가 아님 |
| V07 | 새 세션 생성 | 연결 프로젝트의 새 세션을 생성하고 ID를 회수한다. | Desktop에 프로젝트 루트를 등록하고 doctor에서 정확히 일치함을 확인했다. `/new` 세 건이 프로젝트 세션에서 완료되고, 수정 release 시험의 후속 메시지도 같은 세션에 연결돼 기본 선택을 확인했다. [왕복 증거](../tests/evidence/rust-stage-b-release-followup.json) |
| V08 | 이미지·파일 입력 | 실제 이미지 내용과 일반 파일을 작업 입력으로 사용한다. | 로컬 PNG 실제 열기·4색 판독·텍스트 파일 읽기를 통과했고, Discord 텍스트·PNG 첨부를 읽어 marker·색상 답변까지 전달했다. 사용자가 명시 `/file` 요청의 결과 파일 첨부 도착을 확인했다. |
| V09 | 결과물 반환 | Codex 최종 답변의 텍스트를 원래 대화에 전달한다. 파일은 사용자가 `/file path`로 명시 요청했을 때 경로의 로컬 파일을 원래 대화에 첨부한다. 상대 경로는 프로젝트 기준이고 절대 경로는 지정 위치를 사용한다. | 프로젝트 파일을 첨부해 사용자가 marker `DISCODEX-RESULT-OK`를 확인했다. 프로젝트 밖 절대 경로는 코드상 허용하지만 실제 첨부는 아직 확인하지 않았다. [사용자 확인 기록](../tests/evidence/rust-stage-d-file-roundtrip-user-reported.json). |
| V10 | 앱과의 동시 사용 | 세션·추가 입력의 대상이 섞이지 않고 원래 요청에 답한다. | 미실행: 허용 채널·등록 DM의 일반 왕복과 Rust App Tools 단독 same-turn steer는 각각 확인했지만, Discord steer 및 앱 직접 입력·여러 Discord 대화와의 동시 경합은 확인하지 않았다. [Discord 왕복 증거](../tests/evidence/rust-stage-b-release-followup.json), [Rust steer 증거](../tests/evidence/rust-gate-a-steer.json) |

기존 세션 텍스트 왕복·same-turn steer, 허용 채널·등록 DM, 프로젝트 지정 `/new`, 텍스트·PNG 입력, 사용자 확인 `/file` 첨부를 통과했다. V05·V06은 사용자 결정으로 범위에서 제외했다. 새 세션 Full Access, 대화 간 동시 입력, 전체 장애 복구와 운영 성능은 추가 실증이 남았다.

### 8.5. 세부 검증: 세션·메시지·관찰

| ID | 확인할 상황 | 기대 결과 |
| --- | --- | --- |
| V11 | 같은 이름의 세션, project_id 누락, `\\?\` 접두사, 경로 대소문자·구분자, 링크·워크트리 | 정확한 프로젝트 소속과 세션 ID로 선택된다. 지원하는 경로 범위를 정한다. |
| V12 | 네이티브 Windows·WSL·원격 호스트·다른 CODEX_HOME | 대상 앱과 같은 계정·호스트·이력 저장소를 읽는다. 현재 Windows의 관측 결과를 다른 환경에 자동 적용하지 않는다. |
| V13 | 열린 세션·배경 세션·아직 로드하지 않은 기존 세션 | 각 상태에서 선택·입력이 가능한지 확인하고, 앱에서 세션을 여는 동작이 필요한 경우 절차를 명시한다. |
| V14 | 작업 중 연속 입력 | 실제 inProgress 턴에 추가 입력을 보내 같은 턴의 최종 응답 변경이 통과했다. 입력별 접수와 응답 귀속을 추적하며, 여러 대화의 동시 입력은 별도 검증한다. |
| V15 | 여러 DM·채널·사용자가 같은 세션 또는 서로 다른 세션에 입력 | 요청마다 원래 대화와 세션을 유지한다. 기본 세션 변경이 이미 접수한 요청을 바꾸지 않는다. |
| V16 | 한글·줄바꿈·코드·따옴표·백틱·명령처럼 보이는 일반 본문 | 메시지 본문이 원문으로 전달되고, 중계 프로그램의 셸 명령이나 별도 제어 입력으로 오해되지 않는다. |
| V17 | 기존 앱에 작성 중인 초안·첨부, 창 전환·여러 앱 창 | 사용자 초안과 봇 입력을 구분한다. 올바른 창·세션·입력 대상을 다시 확인할 수 있다. |
| V18 | paginated 이력·기존 JSONL 이력, DB·WAL 갱신, 긴 대화 | 형식별로 새 항목을 읽고 재시작 가능한 커서를 저장한다. 파일 수정 시간 하나에만 의존하지 않는다. |
| V19 | 중간 메시지의 추가·수정, 긴 도구 실행, 질문 대기, 실패·중단 | 항목 ID·변경 상태로 새 진행만 전달하고, 잠시 출력이 없는 상태를 완료로 확정하지 않는다. |
| V20 | 호스트 도구의 페이지네이션·본문 절단·DB 최종 본문 | 전체 최종 답변과 필요한 첨부를 회수한다. 도구 출력·내부 추론 등 중계 대상이 아닌 항목은 사용자 답변과 구분한다. |
| V21 | 디스코드 요청과 앱에서 직접 한 요청이 같은 세션에 섞임 | 디스코드 요청에 연결된 작업만 추적한다. 시각이나 본문 유사성만으로 출처를 확정하지 않는다. |
| V22 | 예외 승인 대기 | 예외 대기를 감지해 운영자에게 알린다. 승인 응답 기능은 범위 밖이며 일반 추가 입력과 구분한다. |
| V23 | OS 접근성·입력 방식, 앱의 최소화·가림·다른 가상 데스크톱·잠금·RDP 연결 종료 | 지원 가능한 상태를 실제 확인한다. 잠금 상태나 전경 제어가 필요한 상태에서의 운영 조건을 명시한다. |

### 8.6. 세부 검증: 디스코드·파일·복구·운영

| ID | 확인할 상황 | 기대 결과 |
| --- | --- | --- |
| V24 | 멘션 없는 허용 채널 메시지와 첨부 수신 | 필요한 Gateway 이벤트와 MESSAGE_CONTENT 설정·사용 권한을 확인한다. DM에서 수신된다는 사실만으로 채널 수신도 된다고 판단하지 않는다. |
| V25 | 채널 접근·발신·답글·첨부 권한, DM 발신 차단 | 실제 허용 채널과 DM에서 요청·답변·파일이 왕복한다. 권한 변경·채널 삭제·사용자 차단 시 실패를 알린다. |
| V26 | 허용 채널의 미등록 DM 사용자, 비허용 채널, 미등록 사용자 DM, 허용 목록 변경 | 합의한 접근 조건을 메시지·세션 선택·생성·추가 입력에 일관되게 적용한다. |
| V27 | 디스코드 재접속·이벤트 중복, 봇 자신의 메시지, 웹훅·다른 봇 메시지 | 메시지 ID로 중복을 식별하고 순환 실행을 막는다. 다른 봇 입력의 처리 정책도 정한다. |
| V28 | 긴 답변·코드 블록·멘션 문자열·빠른 진행 갱신·HTTP 429 | 본문을 보존해 분할·첨부하고, 진행 메시지 갱신을 묶는다. 제한 응답의 헤더와 재시도 지연을 따른다. 멘션 처리 정책을 정한다. |
| V29 | 세션 선택·생성 버튼의 응답 지연과 긴 작업 | 상호작용을 제시간에 접수 처리한다. 진행과 최종 결과 전달을 만료된 상호작용 토큰 하나에 의존시키지 않는다. |
| V30 | 여러 파일·한글/동일 파일명·공백 경로·내용 없는 첨부 메시지·다운로드 실패·서명 URL 만료 | 본문과 첨부를 하나의 요청으로 연결한다. 앱이 읽을 수 있는 실제 파일을 제공하고 파일별 오류를 알린다. |
| V31 | 큰 파일·이미지 형식·업로드 한도·원격 컴퓨터의 결과 경로 | 대상 환경의 실제 제한과 접근 가능 경로를 확인한다. 지원 형식·크기와 실패 시 표시를 정한다. |
| V32 | 파일 캐시·임시 파일·사용자 제공 파일명·완료 전 정리 | 중계용 저장 위치와 보존 기간을 정한다. 요청별 파일이 섞이지 않고 Codex가 사용하는 동안 유지된다. |
| V33 | 앱 또는 브릿지 재시작·앱 종료·절전·네트워크 단절 | 연결 상태와 대기·실행·답변 전달 상태를 복원한다. 기존 세션·기본 선택·관찰 커서를 이어 쓴다. |
| V34 | 입력 직후 접수 확인 유실, 답변 발신 직후 ACK 유실, 재시도 | 실행·발신 여부를 조회해 중복을 줄인다. 결과가 불명확하면 전달 상태를 표시하고 재실행 여부를 결정할 수 있게 한다. |
| V35 | SQLite 동시 읽기·WAL 체크포인트·DB 교체·잠금·스키마 변경 | 읽기 전용 접근을 유지하며 앱의 정상 저장을 방해하지 않는다. 지원하지 않는 스키마는 탐지해 연결 상태로 알린다. |
| V36 | 앱·CLI 업데이트, 기능 플래그·언어·창 크기 변경 | 앱 버전·이력 형식·UI 선택자 호환성을 확인한다. 공개 소스·설치 바이너리·실제 실행 결과를 구분해 기록한다. |
| V37 | 큰 이력 DB·여러 세션의 반복 관찰 | 인덱스와 커서로 필요한 변경만 읽는다. 수신→앱 접수, 답변 완료→디스코드 도착 지연 및 CPU·메모리·읽기 비용을 측정한다. 목표 수치는 측정 후 정한다. |
| V38 | 최초 설정과 재실행 | 프로젝트·봇 연결 정보·허용 목록으로 실행하고 앱의 기존 로그인을 활용한다. 상주 에이전트나 추가 서비스가 필요하면 그 수와 지연·운영 부담을 평가한다. |

V11~V38 검증 상태 (2026-11-14): 부분 통과는 코드·단위 검사 또는 대표 왕복까지만 확인했다는 뜻이며, 각 행에 적힌 잔여 시나리오는 통과로 간주하지 않는다.

| ID | 현재 상태와 확인 범위 |
| --- | --- |
| V11 | 부분 통과: 세션 분류는 프로젝트 경로 정규화와 정확한 경로 일치를 사용한다. `/file`은 상대 경로를 프로젝트 기준으로, 절대 경로는 입력 위치에서 해석하며 프로젝트 밖 경로도 코드상 허용한다. 사용자가 프로젝트 내부 파일 첨부를 확인했지만 프로젝트 밖 경로·링크·워크트리 실사용은 확인하지 않았다. [파일 명령 증거](../tests/evidence/rust-stage-d-file-command.json) |
| V12 | 범위 밖: 이번 배포는 native Windows x64 한 호스트다. WSL·macOS·Linux·원격 호스트·다른 CODEX_HOME을 지원하지 않는다. |
| V13 | 미실행: 열림·배경·미로드 세션의 차이를 따로 시험하지 않았다. |
| V14 | 부분 통과: Rust App Tools same-turn steer와 `/new` 뒤 같은 세션의 후속 입력을 확인했다. Discord에서 장시간 실행 중 여러 steer 입력을 보낸 시험은 미실행. [steer 증거](../tests/evidence/rust-gate-a-steer.json), [Discord 증거](../tests/evidence/rust-stage-b-release-followup.json) |
| V15 | 부분 통과: 세션 소유권 단위 검사는 같은 대화의 동시 입력을 허용하고 다른 대화가 활성 세션을 가져가는 것을 차단하며, 기존 소유자의 요청이 모두 끝난 뒤 재할당을 허용한다. 서로 다른 세션을 동시에 사용하는 DM·채널 왕복과 실제 응답 귀속은 미실행이다. [소유권 코드·검사](../src/store.rs) |
| V16 | 부분 통과: 특수 문자가 있는 독립 Rust echo와 실제 Discord 텍스트 왕복을 확인했다. 전체 문자 조합을 Discord에서 반복하지 않았다. [echo 증거](../tests/evidence/rust-gate-a-echo.json), [Discord 증거](../tests/evidence/rust-stage-b-release-followup.json) |
| V17 | 미실행: 앱 초안·첨부가 열린 상태에서 사용자의 앱 입력과 브릿지 입력이 겹치는 시험은 하지 않았다. |
| V18 | 부분 통과: history cursor로 9페이지·443개 요약을 읽었다. 라이브 WAL 변경·긴 이력의 프로세스 재시작 cursor 연속성은 별도 실증하지 않았다. [history 증거](../tests/evidence/rust-stage-b-release-followup.json) |
| V19 | 부분 통과: commentary 진행과 `waitingOnApproval` 감지 경로를 구현했다. 장시간 도구 실행·사용자 질문·실패·중단을 각기 실 Discord에서 확인하지 않았다. |
| V20 | 부분 통과: 최종 답변 본문 추출과 대표 왕복을 확인했다. Unicode·코드 펜스 분할 단위 검사와 앞 조각 실패/불확정 시 후속 조각 보류 검사는 통과했다. 긴 답변 분할·본문 절단 경계의 실 Discord 시험은 미실행. [후속 검사](../tests/evidence/rust-stage-e-terminal-chunk-ordering.json) |
| V21 | 미실행: 같은 세션에서 앱 직접 요청과 Discord 요청을 동시에 보내는 시험을 하지 않았다. |
| V22 | 부분 통과: `waitingOnApproval` 감지 경로는 구현했다. 예외 승인 대기 중 Discord 알림 왕복은 실증하지 않았다. 승인 응답 자체는 범위 밖이다. |
| V23 | 미실행: 잠금·RDP 종료·최소화 등 OS UI 상태는 별도 시험하지 않았다. 브릿지는 UI 자동화 경로를 쓰지 않는다. |
| V24 | 통과: 허용 채널의 멘션 없는 텍스트와 첨부 왕복, `MESSAGE_CONTENT` Identify를 확인했다. [Discord 증거](../tests/evidence/rust-stage-b-release-followup.json) |
| V25 | 부분 통과: 채널 권한 read-only 진단, 채널·DM 텍스트 및 `/file` 첨부를 확인했다. 권한 철회·DM 차단 후 동작은 미실행. [doctor·Discord 증거](../tests/evidence/rust-stage-b-release-followup.json) |
| V26 | 부분 통과: 허용 정책 분기와 `/file` 권한 검사는 자동 검사했다. 비허용 채널·사용자 입력을 실제 Discord에서 보내는 시험은 하지 않았다. |
| V27 | 부분 통과: interaction dedupe와 봇·웹훅 필터를 구현·단위 검사했다. Gateway 재접속 중 중복 이벤트를 실 Discord에서 주입하지 않았다. |
| V28 | 부분 통과: 메시지 분할과 로컬 429 `retry-after` hook을 개별 확인했다. 전체 HTTP 재시도 loop 및 실 Discord 429는 미검증. 전체 기본/probe suite는 새 hook 추가 후 재실행하지 않았다. |
| V29 | 부분 통과: 전역 명령 6개 교체와 허용 guild의 현재 애플리케이션 명령 정리를 확인했고, 사용자가 현재 봇 메뉴가 잘 된다고 보고했다. 이전 봇 명령이 함께 보인다는 보고가 있으며, 현재 앱은 자기 애플리케이션 소유 명령만 교체한다. 기존 명령의 앱 소유자 구분과 지연 상황은 미확인이다. [전역 명령 교체 증거](../tests/evidence/rust-stage-b-global-command-replacement.json), [사용자 확인·후보 실행 증거](../tests/evidence/rust-stage-e-observed-input-persistence.json) |
| V30 | 부분 통과: 한 요청의 텍스트·PNG 첨부와 `/file` 결과 파일을 확인했다. 동일 파일명 충돌·다운로드 실패·URL 만료는 미실행. |
| V31 | 부분 통과: 이전 구현에서 경로 제한·25 MiB 사전 제한을 검사했고 작은 파일 `/file` 왕복을 확인했다. 현재 소스는 `/file`에 프로젝트 루트 제한이나 자체 업로드 크기 사전 검사를 두지 않는다. 큰 파일의 실제 수용 한도는 확인하지 않았다. |
| V32 | 부분 통과: UUID 캐시·고아 정리·요청 복구를 확인했다. 30일 보존 기간의 실제 만료는 관찰하지 않았다. [복구 증거](../tests/evidence/rust-stage-e-requested-file-recovery.json) |
| V33 | 부분 통과: Desktop 재시작 뒤 새 pipe 재연결과 요청 상태 복구를 확인했다. 실제 Discord 요청 진행 중 앱·브릿지·네트워크 단절 조합은 미실증. [재연결 증거](../tests/evidence/rust-gate-a-app-restart.json) |
| V34 | 부분 통과: interaction 중복·프로세스 종료 후 `/file` 불확정 상태 복구와 최종 텍스트 조각 전송 중단 시 후속 조각 보류를 단위 검사했다. Discord 발신 직후 실제 ACK 유실은 미실행. [파일 복구](../tests/evidence/rust-stage-e-requested-file-recovery.json), [텍스트 분할 복구](../tests/evidence/rust-stage-e-terminal-chunk-ordering.json) |
| V35 | 부분 통과: doctor가 앱 DB를 read-only로 열고 history를 조회했다. WAL 동시 기록·체크포인트·교체·스키마 변경 장애는 미실행. |
| V36 | 미실행: 앱 업데이트·feature flag·언어·창 설정 변화에 대한 호환 시험을 하지 않았다. |
| V37 | 부분 통과: doctor의 9페이지·443개 history 조회와 이전 doctor 지연 측정을 기록했다. Gateway idle/work CPU·메모리와 메시지 지연은 미측정. [history·doctor 증거](../tests/evidence/rust-stage-b-release-followup.json) |
| V38 | 부분 통과: 현재 PC에서 init 설정·doctor·실행을 확인했다. 별도 Windows 설치와 최초 실행 재현은 미실행. |

### 8.7. 플랫폼 근거

- [ChatGPT Desktop 공식 명령 문서](https://learn.chatgpt.com/docs/reference/commands#deep-links): 기존 세션 열기, 새 채팅의 prompt·path 설정, 자동 제출의 한계.
- [Windows 앱 문서](https://learn.chatgpt.com/docs/app/windows): Windows·WSL의 Codex 홈과 세션 이력 공유에 관한 안내. 실제 운영 환경과 설정은 별도 확인한다.
- [CLI 공식 참조](https://learn.chatgpt.com/docs/cli/reference#codex-queue) 및 [공개 구현 소스](https://github.com/openai/codex/blob/553c764e8b99fa519e9c6eb9b657875ef0f5e1c1/codex-rs/tui/src/session_queue_commands.rs): 텍스트 대기열 기능과 App Server 의존 경로를 구분하는 근거.
- [공식 Computer Use 지원 범위](https://learn.chatgpt.com/docs/computer-use#safety-guidance), [Electron 접근성](https://www.electronjs.org/docs/latest/tutorial/accessibility), [디버깅 옵션](https://www.electronjs.org/docs/latest/api/command-line-switches#--remote-debugging-portport): 공식 도구의 대상 제한과 별도 UI 어댑터의 선행 조건.
- [MCP Events](https://developers.openai.com/plugins/build/mcp-events): 지원되는 대화·실행 환경의 범위. 로컬 Codex 세션에 대한 일반 입력 API로 간주하지 않는다.
- [Discord Gateway](https://docs.discord.com/developers/events/gateway#message-content-intent): 채널 본문·첨부 수신에 영향을 주는 Message Content Intent와 DM 예외.
- [Discord 메시지](https://docs.discord.com/developers/resources/message#create-message): 메시지 본문 제한은 현재 2,000자이며 첨부·답글·발신 권한을 확인해야 한다. 실제 파일 업로드 한도는 대상 환경에서 확인한다.
- [Discord Rate Limits](https://docs.discord.com/developers/topics/rate-limits): 고정한 발신 속도 대신 응답 헤더와 재시도 정보를 사용하는 근거.
- [Discord Interactions](https://docs.discord.com/developers/interactions/receiving-and-responding#interaction-callback): 현재 초기 응답은 3초 이내, 후속 응답 토큰은 15분 유효하므로 긴 Codex 작업의 접수와 결과 전달을 구분한다.


### 8.8. 실제 왕복 테스트 결과

테스트 채팅은 사용자가 명시적으로 생성을 요청한 **discodex 메시지 왕복 테스트**다. Windows 앱에 현재 폴더가 프로젝트로 등록되지 않아 기본 로컬 폴더에 생성했다. 세션 ID·실행 폴더·허용 범위는 [테스트 세션 기록](../tests/evidence/test-session.json)에 남겼다.

| 시험 | 실측 결과 | 근거 |
| --- | --- | --- |
| 독립 프로세스의 MCP 초기화·읽기 | 통과. 번들 App Tools MCP를 별도 Node 프로세스로 실행하고 현재 앱의 세션을 읽었다. | [초기 검사](../tests/evidence/desktop-mcp-inspect.json) |
| 호출자 채팅 정보 생략 | 예상대로 거부. MCP 오류 -32602와 executor 메타데이터 필요 메시지를 반환했다. | [카탈로그·오류 응답](../tests/evidence/desktop-mcp-catalog.json) |
| 텍스트 원문과 최종 답변 | 통과. 한글·줄바꿈·따옴표·백틱·역슬래시를 포함한 원문과 고유 응답을 대조했다. | [텍스트 왕복](../tests/evidence/desktop-mcp-echo-2.json) |
| 세션 맥락 유지 | 통과. 임의 기억값을 알려준 다음, 재제공 없이 후속 요청에서 회수했다. | [맥락 시험](../tests/evidence/desktop-mcp-context.json) |
| 최소 MCP 환경·클라이언트 재기동 | 통과. MCP 자식 프로세스의 CODEX_* 환경을 앱 파이프 변수만 남겨도 읽기·새 텍스트 왕복이 성공했다. 실제 호출자 ID는 클라이언트가 정상 executor 문맥에서 얻어 요청 메타데이터로 전달했다. | [최소 환경 읽기](../tests/evidence/desktop-mcp-minimal-env.json), [최소 환경 왕복](../tests/evidence/desktop-mcp-echo-minimal-env.json) |
| 이미지·일반 파일·결과 파일 | 수동 승인 후 통과. PNG를 imageView로 열어 사분면 색 4개를 판독하고, 텍스트를 읽어 결과 파일을 만든 뒤 내용·경로를 회수했다. | [파일 시험 최종 결과](../tests/evidence/desktop-mcp-media-recovered.json) |
| 진행 상태·실제 승인 대기 | 통과. 완료 전에 진행 메시지와 activeFlags의 waitingOnApproval을 읽었다. 승인 응답 자체는 사용자가 앱에서 처리했다. | [승인 대기 관측](../tests/evidence/desktop-mcp-approval.json) |
| 과거 답변 페이지네이션 | 통과. 3페이지를 조회해 첫 준비 답변의 ID와 본문을 찾았다. | [페이지 조회](../tests/evidence/desktop-mcp-pagination.json) |
| 1차 시험 종료 상태 | 확인. 해당 시점의 테스트 채팅 7개 턴이 모두 completed이며 앱 상태는 idle이었다. | [종료 상태](../tests/evidence/desktop-mcp-post-state.json) |
| wait_threads | 실패. 이 환경에서 MCP 오류 -32000을 반환했다. read_thread와 DB 관찰은 계속 동작했다. | [승인 대기 관측](../tests/evidence/desktop-mcp-approval.json) |
| 승인 응답·직접 중단 인터페이스 | 현재 카탈로그 57개에 해당 메서드가 없다. 텍스트로 예·중단을 보내는 것을 실제 승인·중단 API와 동일하게 취급하지 않는다. | [도구 카탈로그](../tests/evidence/desktop-mcp-catalog.json) |

텍스트 자동 검증 4건의 전송 호출 직전부터 DB 완료 관측까지는 각각 2.783초, 2.723초, 2.718초, 2.315초였다. 현재 환경의 소수 표본이며, 클라이언트 기동이나 디스코드 네트워크를 포함하는 지연 목표는 아니다. 파일 시험은 수동 승인 대기를 포함했으므로 회복 조회에 걸린 시간을 전체 처리 시간으로 해석하지 않는다.

#### 구현 시 지켜야 할 관측 결과

- App Tools MCP는 Codex App Server와 다른 인터페이스다. 검증 클라이언트가 시작한 것은 기존 번들의 Node MCP 프로세스이며, Codex App Server 명령이나 thread RPC를 직접 호출하지 않았다. 대상 앱 자체는 기존 내부 실행 엔진을 계속 사용한다.
- 앱이 제공한 CODEX_APP_TOOLS_PIPE_PATH와 실제 executor의 호출자 채팅 메타데이터가 전제다. 일반 터미널·로그인 시 자동 실행, 앱 재시작 뒤 연결 정보 갱신, 호출자 작업 종료 이후의 수명은 아직 실증하지 않았다.
- 전송 결과는 대상 threadId만 반환했다. 입력을 찾고 턴 ID를 연결하는 관찰이 필요하다. 여러 디스코드 요청에는 별도 상관 ID와 동시성 처리가 필요하다.
- 이번 MCP 전송은 일반 userMessage가 아니라 codex_app의 functionCallOutput 안에 codex_delegation 형태로 저장됐다. 이 턴들의 first_user_item_id는 비어 있었다. 입력 항목을 userMessage나 그 참조로만 찾으면 누락된다.
- 이력의 위임 입력과 최종 메시지를 구분한다. 앱의 기존 승인 정책은 계속 적용되며, 브릿지의 메시지 전달 성공이 승인 처리 성공을 의미하지 않는다.
- 실제 봇 접속·DM/채널 수신·첨부 다운로드와 결과 업로드, 여러 사용자 동시 입력, 앱 재시작·중단 시험은 실행하지 않았다. 위 결과는 기존 앱 세션 연동 가능성에 대한 검증이다.

#### 재현 도구

[검증 스크립트](../scripts/desktop_mcp_probe.py)는 Python 표준 라이브러리와 앱에 이미 설치된 Node·MCP 번들을 사용한다. 연결 정보가 제공된 Codex 실행 환경에서 실행한다. 파이프 값·인증 정보는 결과 파일에 저장하지 않는다.

~~~powershell
python scripts/desktop_mcp_probe.py inspect --minimal-env --output tests/evidence/desktop-mcp-minimal-env.json
python scripts/desktop_mcp_probe.py echo --minimal-env --target 01a1d351-d2ef-77e3-9a74-8887c0e5edc2 --output tests/evidence/desktop-mcp-echo-minimal-env.json
~~~

실제 메시지를 보내는 재실행은 사용자가 요청한 테스트 범위에서 전용 테스트 채팅을 대상으로 한다. 최초 텍스트 시험의 관찰기 오판은 위임 입력 형식 미처리 때문이었고, 수정 후 통과했다. [최초 실패 기록](../tests/evidence/desktop-mcp-echo-1.json)은 보존한다. [최초 파일 시험 기록](../tests/evidence/desktop-mcp-media.json)은 승인 대기 중 시간 초과를 기록하며, 같은 요청을 재전송하지 않고 수동 승인 뒤 최종 결과를 회수했다.


### 8.9. 범위 변경 및 작업 중 steer 실증

사용자는 Full Access 운영을 전제로 승인 응답·실제 작업 중단 기능을 제외하고, 추가 메시지로 작업 방향을 수정하는 steer를 사용하기로 했다.

[steer 검증 스크립트](../scripts/desktop_steer_probe.py)로 기존 테스트 세션에 합성 대기 작업을 시작한 뒤 진행 메시지와 inProgress 상태를 확인하고, 최종 응답 문자열을 바꾸는 추가 메시지를 보냈다.

- 추가 입력 전 실행 중인 상태를 확인한 시점은 첫 전송 시작 후 5.859초였다.
- 원래 입력과 추가 입력의 턴 ID가 일치했다. 서로 다른 입력 항목 2개가 같은 턴에 기록됐다.
- 최종 답변은 원래 값 대신 추가 메시지에서 지정한 값으로 변경됐다.
- MCP로 읽은 최종 답변과 DB의 최종 메시지가 일치했다.
- 전체 합성 시험은 19.245초였으며, 8초 대기 작업과 모델 처리를 포함한다. 종료 상태는 idle이다.
- 결과는 다음 턴의 대기 입력이 아니라 같은 턴 steer로 판정했다. [실증 결과 JSON](../tests/evidence/desktop-mcp-steer.json)

시험은 기존 세션 권한 상태에서 파일 변경 없이 수행했다. 앱의 Full Access 설정을 이번 시험에서 변경하거나, 모든 외부 도구의 승인 정책까지 면제됨을 검증한 것은 아니다. 초기 연결 시 실제 세션 권한을 확인한다.

[공식 Queue·Steer 설명](https://developers.openai.com/blog/mastering-codex-remote-for-engineering#2-learn-the-difference-between-queue-and-steer)은 Queue를 다음 턴 대기, Steer를 진행 중 작업에 지시를 추가하는 동작으로 구분한다. [공식 권한 설명](https://learn.chatgpt.com/docs/permissions#scope-and-enforcement)에 따라 로컬 권한과 커넥터·MCP 등의 별도 제어는 구분한다.

### 8.10. Rust 단일 바이너리 구현 방침

사용자가 구현 언어를 Rust, 배포 형태를 단일 바이너리로 지정했다. [구현 지시서](../GOAL.md)에 관문 A~F, 앱 어댑터·Discord·관찰·저장·파일의 역할과 실제 환경의 완료 기준을 정리했다.

- 현재 실증은 Python이 설치된 Node MCP 번들을 호출한 결과다. Rust 직접 연결 성공이나 일반 터미널의 무문맥 자동 연결을 입증한 결과는 아니다.
- 첫 관문은 앱이 제공한 실제 연결 문맥을 사용하는 Rust native IPC 왕복·같은 턴 steer·부모 턴 종료 후 연결 수명·재시작 복구다. Node·Python·CLI를 실행하는 방식으로 관문을 대체하지 않는다.
- 첫 구현은 Windows 로컬 환경, 대화별 기본 세션 하나, 실행 중 턴의 소유 대화 하나를 기본값으로 한다. 다른 대화의 입력·응답이 섞이지 않게 하고 실제 동시성·복구 시험으로 확인한다.
- 실제 Discord DM·채널·첨부·발신 시험과 개발 런타임 없는 Windows에서의 릴리스 재현까지 통과해야 구현 완료다. 기존 실증과 실패 기록은 보존한다.
- 이후 사용자 결정으로 Rust의 설정원은 `discodex.toml` 하나로 통일했다. 기존 Python·Node 실증의 환경변수 사용 기록은 당시 재현 근거로 보존하며, Rust 운영 설정 방식으로 채택하지 않는다.

### 8.11. Rust 직접 IPC 진척

2026-11-14 Windows x86_64에서 설치된 App Tools 번들 `26.1106.51428`을 기준으로 Rust native named pipe 클라이언트를 구현하고 실제 앱에 연결했다. Rust 프로세스는 TOML의 pipe·호출자 값만 사용했다. 환경변수 fallback, MCP stdio, Codex App Server, Node·Python·CLI 자식 프로세스는 사용하지 않았다.

- read-only `doctor`가 native pipe에 연결해 `tools/list`를 `threadStartKind: all`로 호출했고 57개 도구를 읽었다. `list_projects`, `list_threads`, 실제 caller의 `read_thread`가 응답했다.
- `state_5.sqlite`와 `thread_history_1.sqlite`를 SQLite read-only로 열고 `thread_turns`·`thread_items` schema를 확인했다. DB 변경이나 앱 DB 쓰기는 수행하지 않았다.
- [Rust echo 증거](../tests/evidence/rust-gate-a-echo.json): 전용 테스트 세션의 `functionCallOutput` 위임 입력을 찾아 턴에 연결했고, 원문 포함 입력의 완료·최종 답변 및 App Tools/DB 최종 항목 일치가 통과했다.
- [Rust 맥락 증거](../tests/evidence/rust-gate-a-context.json): 합성 기억값을 다음 입력에서 회수했다.
- [Rust steer 증거](../tests/evidence/rust-gate-a-steer.json): 진행 표식을 먼저 확인한 뒤 추가 입력을 보냈고 두 입력이 같은 실제 턴 ID에 연결됐다. 수정된 최종 답변도 App Tools와 DB에서 일치했다.
- [Rust caller 수명 증거](../tests/evidence/rust-gate-a-lifetime.json): 이전 assistant 턴이 끝나 caller가 idle인 상태를 확인했다. Rust 프로세스가 pipe를 닫고 TOML을 다시 읽어 재연결한 뒤 전용 테스트 세션에 새 echo를 보내 최종 답변까지 확인했다.
- [Rust idle 대기 증거](../tests/evidence/rust-gate-a-idle.json): read-only history DB 대기가 한 번 152초 만에 completed를 확인했고 메시지는 보내지 않았다. 이후 inProgress timeout과 PowerShell ExitCode 처리 오류가 있었다. 최신 10ms 대기는 9.258초·550회 조회 후 completed를 확인했다. fresh Rust child는 pipe에 재연결하고 caller `completed`를 전송 직전에도 확인한 뒤 승인된 테스트 세션 echo를 완료했다. 최종 답변이 App Tools와 read-only history DB에서 일치했다. [시도 이력](../tests/evidence/rust-gate-a-idle-attempts.json)에 timeout·stack overflow·harness handoff 결과를 기록했다.
- 앱이 제공한 pipe와 caller metadata를 TOML에 저장한 뒤 release doctor가 native pipe·57개 도구·실제 caller 읽기를 통과했다. handoff를 줄이기 위해 Rust idle waiter가 terminal 관측 직후 새 Rust echo 프로세스를 시작하도록 변경했다. 수정된 fresh-process 경로는 fixture 기반 대상 정보와 baseline을 준비하고 caller의 마지막 idle 검사 직후 전송한다. 최신 live 시도에서 재시작·재연결·echo 및 최종 답변 대조가 통과했다. ChatGPT Desktop을 정상 재시작한 뒤 새 앱 제공 pipe로 TOML을 갱신하고 release doctor에서 재연결·caller 읽기를 다시 통과했다. [앱 재시작 증거](../tests/evidence/rust-gate-a-app-restart.json).
- pipe codec의 부분 헤더·부분 본문·복수 프레임·8 MiB 초과·UTF-8/JSON 오류·응답 ID/RPC 오류·불완전 응답 중 연결 종료·요청 timeout의 전달 불확정 처리 시험 8건이 통과했다.
- Windows x86_64 MSVC release 바이너리를 `--locked`로 빌드했다. 기본 명령 목록에 probe는 노출되지 않으며 release 바이너리의 `doctor`도 실제 native pipe·57개 도구·현재 caller 조회를 통과했다.
- 관문 A 종료 시 `doctor`에서 설정한 프로젝트 루트의 앱 등록 일치는 거짓이었다. 이는 당시 연결 클라이언트와 Windows 앱의 프로젝트 등록 차이였다. 테스트 세션은 fixture가 지정한 별도 cwd를 실제 앱 응답과 대조해 사용했다. 이 제한은 다음 섹션에서 기록한 Desktop 프로젝트 등록으로 해소했다.
- 최초 `create_thread` schema 검증 시점에는 실제 프로젝트 세션 생성을 아직 실행하지 않았다. 입력 schema는 `prompt`와 `target`이 필수이며 프로젝트 대상은 `list_projects`의 등록 ID와 `environment.type=local`을 요구했다. 이후 Desktop에 설정 루트를 등록하고 release doctor에서 정확한 경로 일치를 확인했으며 최신 release에서 `/new` 생성 및 첫 답변·같은 세션 후속 메시지 왕복을 통과했다(8.8절 및 후속 release 증거 참조).

이 결과로 관문 A 1~6의 Rust 직접 연결, 도구·세션 읽기, 합성 echo, 맥락 유지, same-turn steer, caller idle에서의 재연결·fresh-process echo, 앱 재시작 후 새 pipe 갱신과 release doctor 재연결을 통과했다. 새 프로세스 시험은 10ms read-only waiter가 `completed`를 확인하고 fresh Rust child가 승인된 전용 테스트 세션 echo를 보내 App Tools와 history DB의 최종 답변이 일치함을 확인했다. 반복 `read_thread`가 stack overflow를 일으킨 idle 대기 경로는 history DB read-only 상태 확인과 새 Rust child의 직접 연결로 바꿨다. 과거 앱 재시작 전의 pipe `NotFound`는 [당시 증거](../tests/evidence/rust-gate-a-current-pipe.json)에 실패 기록으로 보존하며, 앱 재시작 후 성공은 [최신 증거](../tests/evidence/rust-gate-a-app-restart.json)에 남겼다. 당시 미등록이던 프로젝트 루트는 2026-11-14 Desktop 등록·doctor exact-root 확인·`/new` 세 건 실증으로 해결했다. 새 세션의 Full Access와 다른 세션 상태별 입력은 추가 확인이 필요하다.

### 8.12. Rust Discord 단계 착수

2026-11-14 관문 A 통과 후 Discord 단계 B/C의 초기 코드를 추가했다. [Discord 런타임](../src/discord.rs)과 [Bridge 상태 저장](../src/store.rs)에 Serenity 0.12.5의 Gateway·HTTP·상호작용 기능과 Rustls를 연결했고, `run`에서 필요한 Gateway intent와 전역 slash 명령을 사용하도록 했다. 현재 시작 동작은 인증한 애플리케이션의 전역 명령 전체를 여섯 Discodex 명령으로 교체하고, 설정된 허용 채널이 속한 guild에서는 같은 애플리케이션의 서버 전용 명령 전체도 비운다. 최신 후보 시작 로그에서 허용 guild 1곳의 초기화 성공을 확인했다. Discord UI의 실제 명령 목록은 아직 사용자 확인 전이다. 다른 애플리케이션과 설정에 없는 guild는 변경하지 않는다. [후보 실행 증거](../tests/evidence/rust-stage-e-observed-input-persistence.json).

- 허용 채널 ID와 DM 사용자 ID를 독립 판정하고, 봇·웹훅 메시지를 제외한다. 허용된 일반 텍스트는 멘션 없이 대화별 기본 세션으로 전달한다.
- `/sessions`, `/use`, `/new`, `/send`, `/status`, `/file`의 핸들러를 추가했다. 세션 목록과 직접 지정은 설정 루트와 `cwd`가 정규화 후 정확히 같은 세션만 대상으로 한다. `/new`는 실제 앱 프로젝트 ID가 없으면 등록 안내를 반환하고 projectless로 우회하지 않는다. `/file`은 상대 경로를 프로젝트 루트에서, 절대 경로를 지정 위치에서 확인한다.
- Bridge DB에 대화별 세션 선택, Discord 요청 ID dedupe, 첨부 메타데이터, 세션별 대화 소유권 및 발신 outbox를 저장한다. 완료 답변은 앱 history DB에서 `final_agent_item_id`가 가리키는 본문만 읽는다. 앱 DB는 read-only로 유지한다.
- 첨부는 Discord CDN HTTPS 주소만 받고 파일별 25 MiB·요청당 50 MiB·첨부 캐시 총 1 GiB로 제한한다. UUID 내부 파일명으로 캐시하고 원본 파일명·경로·형식·크기를 브릿지 DB에 저장한다. 본문 뒤 별도 첨부 구획에 경로를 전달하며 본문이 비어도 첨부를 처리한다.
- Codex 답변의 Markdown 링크·인라인 코드·로컬 경로는 분석하지 않으며 자동 파일 첨부도 하지 않는다. 사용자가 `/file path`로 요청하면 상대 경로는 프로젝트 루트 기준으로, 절대 경로는 지정한 위치에서 찾은 실제 파일 하나를 Discord 대화에 보낸다. `/file`은 브릿지에서 처리하며 Codex 도구·프롬프트 기능으로 제공하지 않는다.
- `phase=commentary` 항목을 15초 간격으로 묶어 진행 outbox에 넣고, 완료 답변은 `final_agent_item_id` 본문으로 전달한다. 확인한 상태 schema에는 `waitingOnInput` 신호가 없어 질문은 commentary/최종 답변 내용으로 전달한다. 같은 Discord 대화의 다음 입력은 기본 선택 세션으로 간다. `read_thread`는 10초마다 시도하고 직렬 App Tools 클라이언트가 바쁘면 해당 조회를 건너뛰며, 각 호출 제한은 8초다. `activeFlags.waitingOnApproval`은 별도 알림으로 알린다. 승인·중단 호출은 구현하지 않았다.
- 최종·진행 텍스트는 SQLite outbox에 저장한 뒤 발신한다. 새 최종 답변에 파일 항목을 만들지 않는다. 구버전 DB의 대기 파일 항목도 자동 전송하지 않고 실패 처리한다. `/file` 첨부는 interaction에서 명시적으로 요청한 한 파일을 직접 발신하며, Discord 성공 여부를 interaction 응답으로 알린다. 텍스트 outbox는 기존처럼 항목별 전달 상태를 보존한다.
- 앱 입력 전 원문·이력 기준점·Discord 출처와 App Tools envelope의 `callId`·caller `turnId`를 상태 DB에 저장한다. 이력에서 최초 입력을 관찰하면 target input item ID와 실제 turn ID를 보존하고, 재기동 뒤에는 저장된 ID로 항목을 고정해 현재 허용 목록·프로젝트 소속을 다시 확인한 뒤 앱 입력을 재전송하지 않고 관찰을 재개한다. cursor 뒤 같은 prompt가 여러 항목에 일치하면 임의 귀속하지 않고 원래 Discord 대화에 알린 뒤 자동 답변 전달을 중지하고, `correlation_ambiguous` 상태·세션 점유·재시작 관찰 복구를 유지한다. App Tools ACK는 target input ID를 주지 않아 같은 prompt 충돌의 실제 상관은 미확증이다. 세션 소유권은 미완료 요청에서 다시 계산한다. 최종 상태는 결과 outbox를 예약한 뒤 기록한다. 호출 추적 저장과 startup schema 검증을 포함한 release 빌드는 성공했으며 실제 장애 주입은 남아 있다.
- App Tools `tools/call` 호출 ID·caller turn ID를 호출 직전 상태 전이와 함께 저장한다. 새 코드의 `preparing_send`·`preparing_create`는 추적 ID가 아직 없는 미전송 구간이므로 재기동 시 `failed`로 분류한다. 추적 저장과 `sending`·`creating` 전이는 한 DB 갱신으로 이뤄지고, 그 이후 중단은 전송 가능성이 있어 자동 재전송하지 않는다. 구버전의 `sending`·`creating` 행은 추적 ID가 비어 있어도 전송 여부를 단정하지 않아 기존 복구 동작을 유지한다.
- 재기동 시 `receiving_attachments`·`received`·새 준비 상태는 앱 전송 전 중단으로 `failed`, `creating`은 중복 생성을 피하기 위해 `uncertain`으로 바꾼다. `/new`는 외부 create call 직전에만 `creating`을 기록하고, 생성 후 관찰 기준점을 저장하지 못하면 불확정 상태로 중단한다. `sending`·`observing` 및 관찰 정보가 있는 `uncertain`은 입력을 재전송하지 않고 history 관찰만 재개한다. 대기 outbox는 Discord GET으로 현재 channel ID 또는 DM 수신자를 재확인하고, 허용 목록이 바뀌었거나 대상을 볼 수 없으면 발신하지 않는다. 목적지 확인이 일시 실패해 남은 pending outbox는 연결 중 15초 간격으로 다시 확인한다. 이미 발신을 시작한 결과는 불확정이면 자동 재전송하지 않는다. 첨부 캐시에서는 DB에 저장되지 않은 고아 파일을 시작 시 제거해 다운로드 중단으로 남은 부분 파일이 누적되지 않게 한다. 상태 전이와 재기동 분류는 단위 시험했지만 실제 프로세스 kill/앱 장애 주입은 미실증이다.
- Windows named mutex로 같은 프로젝트의 중복 실행을 막는다. 앱의 요청/응답 DB는 변경하지 않는다.
- `run`·`doctor`는 설정 기준 `data/logs`에 날짜별 로그를 남기고 Discord 토큰·pipe 값을 제외한다. Ctrl+C는 새 작업 접수를 막고 Gateway를 닫은 뒤 ready/message/interaction handler에 이미 진입한 콜백과 활성 작업을 최대 20초 기다린다. 종료 시작 뒤 진입하는 새 콜백은 거절한다. 남은 영속 App Tools 관찰은 재시작 뒤 커서 기준으로 재개할 수 있다. 이 drain 경계는 단위 시험했지만 Serenity 내부 dispatch·실제 Gateway 재연결과 이벤트/ACK·앱/네트워크 장애 조합은 아직 실증하지 않았다.
- `doctor`의 Discord 권한 확인은 인증 후 GET으로 guild roles, bot member roles, channel overwrites를 읽고 Serenity의 permission calculation으로 `VIEW_CHANNEL`, 일반 채널의 `SEND_MESSAGES` 또는 thread의 `SEND_MESSAGES_IN_THREADS`, `ATTACH_FILES`를 확인한다. 갱신된 로컬 토큰으로 인증·Gateway endpoint가 통과했고 허용 guild 채널 1개에서 세 권한을 live 확인했다. `doctor` 자체는 DM 및 privileged intent를 조회하지 않지만, 이후 release Gateway Identify가 `MESSAGE_CONTENT`를 받아들였고 허용 사용자 DM 텍스트 왕복도 통과했다. 대상 세션 Full Access는 실제 앱에서 확인해야 한다.
- `doctor`에는 마지막 live App Tools 기준 bundle `26.1106.51428`과 날짜 `2026-11-14`, 현재 bundle version이 native pipe에서 노출되지 않는 제약, 같은 Windows 사용자 세션에서 앱이 제공한 pipe/caller context를 사용하는 시작 조건을 표시한다. 현재 대상 세션의 Full Access 설정은 앱에서 확인해야 한다.
- Windows x86_64 MSVC target은 `.cargo/config.toml`의 `crt-static`으로 고정했다. 최신 release의 PE imports 7개는 Windows 시스템 DLL만 포함하고 MSVC CRT·SQLite·OpenSSL DLL은 없다. 실행 중 Gateway 프로세스의 직접 자식은 0개였다. [최신 release 증거](../tests/evidence/rust-stage-f-current-release.json).
- 이 정적 검증 기록 시점에는 종료 전 handler drain·재기동 분류·outbox 대상 재확인·첨부 고아 정리의 단위 시험과 Windows release 검사가 통과했으나 Gateway live run은 아직 시작하지 않았다. 당시 DM, intent, 메시지·첨부 왕복도 미실행으로 기록됐다. 이후 실제 Gateway와 단계 B 텍스트 왕복이 통과한 결과는 바로 아래의 최신 [후속 release 증거](../tests/evidence/rust-stage-b-release-followup.json)에 정리했다.
- 당시 최신 Windows x86_64 release `doctor`는 App Tools native pipe·57개 도구·caller 조회와 history 9페이지/443개를 통과했다. Discord bot 인증과 Gateway endpoint가 통과했고 허용 guild 채널 1개의 보기·발신·파일 권한을 확인했다. 2026-11-14에 Windows Desktop에 `discodex` 프로젝트를 등록했고 release doctor가 설정 루트와 정확히 일치함을 read-only로 확인했다. 이전 release에서는 Gateway Identify, `MESSAGE_CONTENT` intent, `/new` 세션 생성·이어진 입력의 같은 세션 처리·허용 채널과 등록 DM 텍스트 왕복, TXT·PNG 입력과 결과 파일 생성을 통과했다. 후속 실행과 후보에서 사용자가 `/file` 첨부 도착, 현재 봇의 slash 메뉴 및 일반 메시지 왕복 성공을 확인했다. 이전 봇 명령도 보인다는 보고가 있어 명령 소유 앱은 확인되지 않았다. 후보의 독립 DB delta는 없어 메뉴·일반 메시지 결과는 사용자 보고로 기록한다. [이전 왕복 증거](../tests/evidence/rust-stage-b-release-followup.json), [현재 `/file` 증거](../tests/evidence/rust-stage-d-file-command.json), [후보 실행 증거](../tests/evidence/rust-stage-e-observed-input-persistence.json), [명령 교체 증거](../tests/evidence/rust-stage-b-global-command-replacement.json).
- 2026-11-14 Stage E 구현에서 `/file` interaction·요청자·대화·파일·Discord 발신 ID·상태를 Bridge SQLite에 별도로 저장한다. interaction 중복은 첨부를 막으며 재시작 시 대기 요청은 실패, 업로드 중 요청은 불확정 처리해 자동 재전송하지 않는다. `/status`에 최근 `/file` 결과를 추가했다. 기본/probe 테스트 51/52개와 당시 Windows x64 release build, doctor, Gateway 연결·여섯 slash 명령 등록이 통과했다. 테스트 하위 프로세스를 SQLite에 `sending` 상태로 두고 비정상 종료한 뒤 새 프로세스가 불확정으로 복구하는 것을 확인했다. 이 Stage E 기록 시점에는 Discord `/file` 업로드 왕복을 수행하지 않았다. [Stage E 증거](../tests/evidence/rust-stage-e-requested-file-recovery.json).
- `list_threads`의 history cursor를 반복 조회해 최근 목록의 50개 제한을 넘는 비보관 Codex 세션을 모으고 중복 ID를 제거한다. read-only `doctor`는 9페이지에서 443개 요약을 읽었다. 프로젝트 테스트 전에는 설정 루트 일치 세션 2개였고, 합성 `/new` 세 건 뒤 최신 doctor는 기존 대화 2개와 새 테스트 세션 3개, 총 5개를 확인했다.
- 프로젝트 등록 전 실행한 후속 static CRT release `doctor`는 로컬 앱 제공 pipe에 연결해 57개 도구와 실제 caller 읽기를 통과했다. 상태·history DB는 read-only였고 당시 설정 루트는 프로젝트 등록부에 없었다. 해당 doctor 호출은 메시지를 보내지 않았다. 이후 Desktop 프로젝트 등록, Gateway 연결, 합성 `/new` 두 건과 일반 채널 메시지 1건의 응답 전달을 별도 live 검증해 같은 [후속 release 증거](../tests/evidence/rust-stage-b-release-followup.json)에 기록했다.
- 사용자가 `/file`로 요청한 프로젝트 파일의 Discord 첨부에서 `DISCODEX-RESULT-OK`를 확인했다. Codex 최종 답변 경로는 자동 업로드하지 않는다. 커서가 저장되지 않은 단계·Gateway 이벤트 유실·전체 ACK/앱/네트워크 장애의 복구, 완전한 graceful drain의 실제 동작도 실증이 남았다. 저장된 App Tools 입력의 관찰과 대기 outbox는 재기동 시 이어갈 수 있고 입력을 자동 재전송하지 않는다. 첨부 캐시는 terminal 요청 30일 뒤에 정리하고 시작 시 DB 미참조 파일도 정리하며 전체 1 GiB 상한을 둔다. 현재 `create_thread` schema에는 권한 설정 인자가 없어 새 세션은 앱 기본 권한을 상속하며, Full Access 확인은 실제 앱에서 별도로 해야 한다. [사용자 확인 기록](../tests/evidence/rust-stage-d-file-roundtrip-user-reported.json).







