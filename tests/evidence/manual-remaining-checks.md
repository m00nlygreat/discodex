# 남은 검증 체크리스트

사용자는 현재 봇의 `/` 메뉴와 일반 메시지 왕복 성공을 확인했다. `/file` 첨부 marker 성공도 별도 기록돼 있다. 메뉴·일반 메시지 확인을 다시 요청하지 않는다. 이전 봇 명령이 함께 보인다는 사용자 보고가 있으며, 이 앱은 현재 Discord 애플리케이션 소유 명령만 교체한다.

마지막 사용자 확인 후보는 `target/candidate-next/x86_64-pc-windows-msvc/release/discodex.exe`이며 같은 설정과 `target/debug/data`를 사용했다. 이후 outbox 실패 기록, 첨부 캐시 경로 검사, 불확정 App Tools 전송 관찰, `/file` 경로 범위, pending outbox 재시도 루프, App Tools 호출 추적·관찰 ID 저장, 요청/outbox 상태 확인, 원자적 설정 init, doctor 준비 상태 검사를 코드 검토로 보완했다. 이 변경을 포함한 Windows x64 MSVC release 빌드는 성공했다. 이후 `/new` 기본 세션 저장 실패 때도 답변 관찰을 계속하도록 수정해 현재 소스는 해당 빌드보다 최신이다. [분할 응답 복구 증거](rust-stage-e-terminal-chunk-ordering.json).

그 뒤 관찰한 App Tools 입력·턴 ID의 저장 실패를 Discord 대화에 한 번 알리고 저장을 재시도하는 소스 변경이 추가됐다. 2026-11-15 최종 release 빌드에 포함됐다.

재기동 뒤 세션 조회가 일시 실패해도 미완료 요청을 15초 간격으로 다시 조회·재개하도록 보완했다. 2026-11-15 최종 release 빌드에 포함됐다.

후속 코드 검토에서 상태 `read_thread`가 바쁜 공유 클라이언트를 점유하지 않게 했고, App Tools 호출 trace 저장 전의 요청 준비 상태를 재기동 시 미전송 실패로 분류하도록 보완했다. 2026-11-15 최종 release 빌드에 포함됐다.

모든 채널 텍스트 응답에서 멘션을 명시적으로 비활성화한 코드 변경도 2026-11-15 최종 release 빌드에 포함됐다.

그 뒤 코드 검사에서 최종 답변 조각 전송 실패 직후 같은 배치의 후속 조각을 억제하도록 보완했다. 전송 전 세션 소유권 획득과 관찰 기준점 저장 실패도 요청 상태에 `failed`로 기록하도록 했다. 2026-11-15 최종 release 빌드에 포함됐다. 테스트·봇 실행은 하지 않았다.

후속 정적 검사에서 `/send`의 attachment ID가 Discord resolved data에 없으면 파일을 누락한 채 prompt만 보낼 수 있음을 확인했다. 이제 첨부를 해석하지 못하면 요청을 보내지 않고 interaction에 오류를 표시한다. 2026-11-15 최종 release 빌드에 포함됐다.

`/new` 준비 상태 저장 실패도 `received`로 남지 않도록 `failed` 상태 기록을 추가했다. 2026-11-15 최종 release 빌드에 포함됐다.

재시작 관찰 복구는 요청이 아직 활성인지 확인하고 해당 Discord 대화가 세션 소유권을 갖는지 검증·복구한 뒤 시작하도록 했다. 다른 대화가 소유 중이면 응답 혼합을 막기 위해 복구를 중단하고 `blocked_busy`를 기록한다. 2026-11-15 최종 release 빌드에 포함됐다.

입력 첨부 캐시 실패와 첨부 메타데이터 저장 실패에서 상태 DB 갱신 오류도 로그에 남기도록 했다. 2026-11-15 최종 release 빌드에 포함됐다.

`/send`와 `/new`에서 세션 사용 중 상태를 저장하지 못한 오류도 로그에 남기도록 했다. 2026-11-15 최종 release 빌드에 포함됐다.

코드 검사에서 `/new`가 복구 가능한 상태가 된 직후, 소유권을 얻기 전 복구 루프가 같은 요청을 먼저 관찰할 수 있는 경합을 확인했다. 새 세션 흐름이 관찰을 예약한 뒤 상태와 소유권을 저장하도록 수정했다. 2026-11-15 최종 release 빌드에 포함됐다.

`/new`·`/send`·관찰 경로에서 실패 상태 저장 오류를 무시하지 않고 로그에 남기도록 보완했다. 2026-11-15 최종 release 빌드에 포함됐다.

Windows 경로 비교에서 드라이브 루트를 drive-relative 경로와 구분하고 extended UNC 경로를 일반 UNC 경로와 같은 형태로 정규화하도록 수정했다. 2026-11-15 최종 release 빌드에 포함됐다.

`doctor`가 진단 전에 `data/logs`를 생성하지 않도록 `init`과 함께 콘솔 로그를 사용하게 했다. 설정된 운영 로그 경로는 `run`에서만 연다. 2026-11-15 최종 release 빌드에 포함됐다.

pipe·caller 설정 누락 상태에서도 `doctor`가 경로·이력·Discord 독립 진단을 출력하고 App Tools 연결만 건너뛰도록 수정했다. caller thread나 프로젝트 등록이 잘못된 경우도 Discord·로컬 상태 점검 후 함께 실패로 표시한다. 2026-11-15 최종 release 빌드에 포함됐다.

전송 완료 뒤 outbox ACK 저장이 실패해 남은 `sending` 상태를 각 dispatch의 직렬 잠금 안에서 `uncertain`으로 회수하도록 했다. 다른 항목이 pending이 아니어도 15초 재시도 루프가 회수 동작을 거친다. 2026-11-15 최종 release 빌드에 포함됐다.

App Tools 연결을 다시 열 때 설정에서 새 caller thread/host 값을 읽은 후 호출 envelope와 첫 session-history host 필터를 만들도록 순서를 수정했다. 2026-11-15 최종 release 빌드에 포함됐다.

## 실제 Discord·Desktop 확인

| 항목 | 상태 | 확인 절차 |
| --- | --- | --- |
| 현재 후보 일반 메시지 왕복 | 통과 (사용자 확인) | 사용자가 현재 봇의 일반 메시지 왕복이 잘 됐다고 보고했다. 독립 Bridge DB delta는 관찰하지 않아 사용자 보고로만 기록한다. 반복하지 않는다. |
| `/file` 결과 파일 | 통과 | 사용자가 현재 실행 중인 후보(PID 2492)에서 `target/discodex-stage-d-result.txt`를 `/file`로 요청하고 첨부 내용 `DISCODEX-RESULT-OK`를 확인했다. 이전 release에서도 확인했다. |
| 현재 봇 slash 메뉴 | 부분 통과 (사용자 확인) | 사용자가 현재 봇 메뉴가 잘 된다고 보고했다. 이전 봇 명령도 남아 있다는 보고가 있다. 이 앱은 현재 애플리케이션의 전역·허용 guild 명령만 교체하며 다른 Discord 애플리케이션의 명령은 관리하지 않는다. [Serenity guild command overwrite](https://docs.rs/serenity/0.12.5/serenity/model/id/struct.GuildId.html#method.set_commands). |
| 새 세션 Full Access | 대기 | 허용 테스트 채널의 `/new` prompt에 `DISCODEX-FULL-ACCESS-CHECK — 이 문자열만 반환하고 파일은 변경하지 마세요.`를 넣고 title은 `Discodex Full Access check`로 지정한다. Desktop에서 방금 만든 세션의 권한이 Full Access인지 확인한다. 파일 변경·외부 전송은 요청하지 않는다. |
| Discord steer·대화 귀속 | 대기 | 허용 채널과 등록 DM에서 `/sessions`로 기존 합성 `/new` 테스트 세션 두 개를 찾아 `/use`로 서로 다르게 선택한다. 채널에서 `DISCODEX-A-START. 파일을 변경하지 마세요. 먼저 DISCODEX-A-WAITING을 보내고 PowerShell Start-Sleep -Seconds 30을 실행하세요. 대기 중 추가 입력이 오면 그 marker를 최종 답변에 포함하고, 없으면 DISCODEX-A-UNSTEERED만 답하세요.`를 보낸다. Desktop에서 `inProgress`인 동안 같은 채널에 `최종 답변 marker를 DISCODEX-A-STEERED로 바꾸세요. 파일은 변경하지 마세요.`를 보내고, 등록 DM에는 `DISCODEX-B-ROUTE만 답하세요. 파일은 변경하지 마세요.`를 보낸다. Desktop에서 각 입력·최종 답변이 의도한 세션에 연결되고 Discord 응답도 원래 채널·DM에 각각 도착했는지 확인한다. 새 세션이나 실제 파일은 만들지 않는다. |
| 별도 Windows PC 재현 | 대기 | ChatGPT Desktop·프로젝트 등록이 준비된 별도 Windows x64 PC에서 실행 파일과 새 로컬 설정으로 `doctor`, `run`, 대표 B~D 왕복을 확인한다. 비밀 설정 파일은 복사하지 않는다. |
| Discord·앱·네트워크 장애 조합 | 대기 | 별도 전용 테스트 세션에서만 접수/발신 ACK 유실, 네트워크 단절, 앱/브릿지 재시작의 결과와 중복 여부를 기록한다. 불확정 결과는 임의 재전송하지 않는다. |
| idle/work 자원·지연 | 대기 | idle 구간과 합성 작업 구간을 나눠 CPU·working set·응답 지연을 측정한다. 모델 처리 시간과 브릿지 지연을 구분한다. |

## 자동 검사 명령

이전 후보의 fmt, Windows x64 전체 target check·Clippy(기본/probe), 기본 테스트 53개, probe 테스트 54개, PE import 정적 확인은 [후보 증거](rust-stage-e-terminal-chunk-ordering.json)에 있다. 2026-11-15 최종 release 빌드가 현재 소스까지 포함해 성공했다. 새 바이너리는 테스트하지 않았다. 개발 중 실행은 `cargo run --locked -- --config .\target\debug\discodex.toml run`을 사용한다.

실행 중인 release 프로세스가 `.exe`를 사용 중이므로 release 재빌드 전에는 봇을 정상 종료한다. 기존 사용자 데이터나 설정은 지우지 않는다.

~~~powershell
cargo fmt --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo check --locked --all-targets --features probe
cargo clippy --locked --all-targets --features probe -- -D warnings
cargo test --locked --features probe
cargo build --release --locked --target x86_64-pc-windows-msvc
~~~

사용자가 추가한 실증 결과는 marker·절차·관측 상태만 기록하고 토큰·Discord ID·메시지 ID는 남기지 않는다.

App Tools reconnect 뒤 시작 당시 `caller_host_id`가 세션 목록 필터와 `/status`에 남을 수 있던 참조를 수정했다. 현재 연결의 host를 조회 경로가 사용한다. 이 변경은 최종 release에 포함되지 않았으며 빌드·테스트·봇 실행은 하지 않았다.

2026-11-15 최종 release 빌드는 현재 소스까지 포함해 성공했다. 복구 요청 필터의 mutex guard를 블록 범위로 제한해 컴파일 오류를 해결했다. 빌드 경고는 사용되지 않는 DesktopClient::exchange 메서드와 Handler.config 필드 두 건이다. 테스트·봇 실행은 하지 않았다.
