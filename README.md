# discodex

Rust 단일 실행 파일로 ChatGPT Desktop Codex 세션과 Discord를 연결하는 브릿지입니다. Rust App Tools 직접 연결 관문 A를 통과했고 Discord Gateway·텍스트/첨부 전달·진행/최종 답변 outbox를 구현했습니다.

사용자가 현재 봇의 `/` 메뉴와 일반 메시지 왕복, `/file` 첨부 성공을 확인했습니다. 이전 봇 명령이 함께 보인다는 보고도 있습니다. 이 코드는 현재 Discord 애플리케이션의 명령만 교체하므로 다른 애플리케이션의 명령은 관리하지 않습니다. 알려진 제한과 남은 확인은 [GOAL.md](GOAL.md) 및 [요구사항 검증](wiki/REQUIREMENT.md)을 참고하세요.

## 빌드

Windows x86_64 MSVC Rust toolchain에서 실행합니다. `Cargo.toml`의 MSRV는 Rust 1.89이며 현재 개발 환경의 rustc 1.96.0으로 확인했습니다.

~~~powershell
cargo build --release --locked --target x86_64-pc-windows-msvc
~~~

결과 실행 파일은 `target/x86_64-pc-windows-msvc/release/discodex.exe`입니다. 운영 설정 `discodex.toml`은 실행 파일 옆에 둡니다.

## 개발 실행

코드를 수정하는 동안에는 debug 실행을 사용합니다. Cargo가 변경된 부분만 다시 컴파일하고 곧바로 실행합니다.

~~~powershell
cargo run --locked -- --config .\target\debug\discodex.toml run
~~~

같은 프로젝트에 대해 이미 실행 중인 브릿지가 있으면 Windows 단일 실행 잠금이 두 번째 실행을 거부합니다. 배포용 release 빌드는 구현을 마친 뒤 한 번 수행합니다.

## 설정

~~~powershell
discodex.exe init
~~~

`init`은 기존 파일을 덮어쓰지 않습니다. 생성된 `discodex.toml`에서 프로젝트 루트, `codex_home`, Discord 봇 토큰 및 허용 ID를 설정합니다. `app_tools_pipe_path`와 `caller_thread_id`는 비워 두고, 대상 ChatGPT Desktop 세션의 Codex에게 현재 앱 연결 문맥을 설정 파일에 기록해 달라고 요청합니다. Codex는 앱이 제공한 값만 반영하고 `doctor`로 확인하므로, 사용자가 값을 알아내거나 채팅에 붙일 필요가 없습니다. 임의로 추측하거나 환경변수에서 값을 읽지 않습니다. 값이 오래됐거나 비어 있으면 현재 앱 문맥에서 받은 값으로 TOML을 갱신한 뒤 다시 실행합니다.

`--config`를 생략하면 현재 작업 디렉터리와 관계없이 실행 파일 옆의 `discodex.toml`을 사용하고, `init`도 그 위치에 생성합니다. `--config`로 다른 파일을 지정하면 TOML 안의 상대 경로는 해당 설정 파일 폴더를 기준으로 해석합니다.

남은 실제 확인 절차와 자동 검사 명령은 [검증 체크리스트](tests/evidence/manual-remaining-checks.md)에 있습니다. 실행 중인 release를 재빌드하기 전에는 먼저 봇을 정상 종료합니다.

~~~powershell
discodex.exe doctor
~~~

`doctor`는 App Tools와 앱 이력 DB를 read-only로 확인하고, Discord GET 요청으로 bot 인증·Gateway 세션 상태·허용 서버 채널을 점검합니다. 인증되면 guild·bot member·채널의 역할 및 permission overwrite를 읽어 일반 채널/스레드 발신과 파일 업로드 권한을 계산합니다. Gateway 연결·명령 등록·메시지 전송·DM 열기는 하지 않습니다. DM 도달성, `MESSAGE_CONTENT` privileged intent, 대상 Codex 세션의 Full Access는 read-only 점검으로 확정할 수 없다고 표시합니다. App Tools 현재 버전은 native pipe에서 노출되지 않아 마지막 실증 버전·날짜를 기준값으로 표시합니다.

`run`과 `doctor`의 진단 로그는 설정 파일 기준 `data/logs`에 날짜별로 저장합니다. Discord 토큰·App Tools pipe 값은 로그에 쓰지 않습니다.

## Discord 실행

`run`은 Gateway에 연결하고 `/sessions [page]`, `/use`, `/new`, `/send`(선택적 첨부 포함), `/status`, `/file path` 명령을 등록합니다. 시작 시 현재 봇 애플리케이션의 전역 명령을 정본 여섯 개로 교체하고, 허용 채널이 속한 서버에서는 같은 애플리케이션의 서버 전용 명령도 모두 비웁니다. 이 정리는 이 앱의 명령만 대상으로 하며 다른 앱과 설정에 없는 서버에는 영향을 주지 않습니다. 허용 ID를 확인하고, `/sessions`에서 프로젝트 세션을 골라야 메시지가 전달됩니다. 첨부는 Discord CDN에서 요청별 캐시로 내려받고 파일별 25 MiB·요청별 50 MiB·캐시 총 1 GiB로 제한합니다. 완료/실패 요청의 캐시 파일은 30일 뒤 정리합니다. Codex 최종 답변에 있는 로컬 경로를 자동 업로드하지 않습니다. 사용자가 `/file path`를 호출하면 경로의 실제 파일 하나를 해당 Discord 대화에 첨부합니다. 상대 경로는 프로젝트 루트에서 해석하고 절대 경로는 지정한 위치를 사용합니다. `/file`은 Discord 사용자용 브릿지 명령이며 Codex 도구로 제공하지 않습니다. 요청별 상태와 발신 메시지 ID를 저장하며 `/status`에 최근 파일 전달을 표시합니다. 중복 interaction은 차단하고 재시작 중 대기 요청은 실패, 전송 중 요청은 불확정으로 남겨 자동 재전송하지 않습니다. 외부 파일 서버 URL을 매핑하거나 프록시하지 않습니다. 진행 문구는 묶어서 전달하고 앱 승인 대기 시 ChatGPT Desktop에서 처리하도록 알립니다. 3시간 넘는 작업은 `/status`에 장기 관찰 상태를 표시하고 30초 간격으로 계속 확인합니다. 종료 때는 새 콜백을 거절하고 종료 전에 시작한 ready/message/interaction 콜백과 작업을 최대 20초 기다립니다. 남은 영속 관찰은 재시작 시 재개하며 Gateway 연결 중 장애 조합은 실제 Discord에서 아직 검증하지 않았습니다. Windows에서 같은 프로젝트의 중복 실행은 차단합니다.

이전 실사용 후보의 정적 검사 기록은 [후보 증거](tests/evidence/rust-stage-e-terminal-chunk-ordering.json)에 있습니다. Windows x64 MSVC release 빌드는 성공했으나 이후 `/new` 기본 세션 저장 실패 때도 응답 관찰을 이어가도록 수정한 소스가 추가되어 최종 빌드가 남아 있습니다. 새 바이너리는 실행하지 않았습니다. 토큰·Discord ID는 증거에 저장하지 않습니다.

현재 소스에는 App Tools 입력·턴 ID 저장 실패 시 원래 Discord 대화에 한 번 알리고 저장 복구를 재시도하는 변경도 포함되어 있습니다. 이 변경은 마지막 release 빌드에 포함되지 않았습니다.

재기동 관찰 복구도 일시적인 App Tools 세션 조회 오류 뒤 15초 간격으로 다시 시도합니다. 이 소스 변경 역시 마지막 release 빌드에 포함되지 않았습니다.

추가 코드 검토에서 상태 `read_thread`는 공유 App Tools 클라이언트가 바쁠 때 건너뛰고 호출당 8초로 제한했습니다. 요청 복구는 App Tools 호출 trace 저장 전의 `preparing_send`·`preparing_create`와 실제 호출 직전의 `sending`·`creating`을 구분합니다. 이 변경들도 마지막 release 빌드에는 포함되지 않았습니다.

모든 채널 텍스트 응답에서 멘션을 명시적으로 비활성화한 변경도 현재 소스에만 포함되어 있습니다.

~~~powershell
discodex.exe run
~~~

## 관문 A 전용 probe

개발 검증용 `probe` feature는 배포용 기본 빌드에 포함되지 않습니다. 이 feature의 메시지 명령은 `tests/evidence/test-session.json`이 지정한 전용 세션만 대상으로 합니다.

~~~powershell
cargo build --locked --features probe
.\target\debug\discodex.exe --config .\target\debug\discodex.toml probe-echo
.\target\debug\discodex.exe --config .\target\debug\discodex.toml probe-context
.\target\debug\discodex.exe --config .\target\debug\discodex.toml probe-steer
.\target\debug\discodex.exe --config .\target\debug\discodex.toml probe-after-turn
New-Item -ItemType Directory -Force .\target\debug\data\probe-logs | Out-Null
.\scripts\rust_gate_a_restart.ps1 -ExecutablePath .\target\debug\discodex.exe -ConfigPath .\target\debug\discodex.toml -EvidenceDirectory .\tests\evidence -LogDirectory .\target\debug\data\probe-logs
~~~

`probe-after-turn`은 caller thread가 idle이 되기를 기다렸다가 pipe를 다시 열고 전용 테스트 세션에 echo를 보냅니다. `probe-wait-idle`은 기본 15분 동안 100ms 간격으로 read-only 상태를 확인하며 `--timeout-seconds`·`--poll-interval-ms`로 제한과 간격을 조정할 수 있습니다. 관문 A의 실제 통과·미검증 항목은 [요구사항 기술 확인](wiki/REQUIREMENT.md#811-rust-직접-ipc-진척), `tests/evidence/rust-gate-a-*.json`, [idle 시도 이력](tests/evidence/rust-gate-a-idle-attempts.json)에서 확인합니다. 이전 프로젝트 등록 불일치는 Desktop 등록과 read-only doctor 검증으로 해소했고, 합성 `/new` 결과 3건 중 수정 release에서 실행한 1건은 이어진 일반 입력까지 동일한 새 세션에 연결돼 기본 선택을 확인했습니다.

`rust_gate_a_restart.ps1`은 read-only history DB에서 caller 턴이 끝났는지 기본 100ms 간격으로 최대 15분 관찰합니다. terminal 상태를 확인한 Rust waiter가 즉시 새 Rust echo 프로세스를 시작하며, 새 프로세스도 DB의 caller 상태를 확인한 뒤 App Tools pipe에 연결해 같은 전용 테스트 세션에 echo를 보냅니다. caller가 active 상태이면 새 메시지를 보내지 않습니다.

