# my-skills

**직접 만든 에이전트 스킬을 한곳에 두고, 모든 코딩 에이전트에서 쓰세요.**

[English](README.md) | **한국어**

[![Rust](https://img.shields.io/badge/built%20with-Rust-orange.svg)](https://www.rust-lang.org/)
[![spec: Agent Skills](https://img.shields.io/badge/spec-Agent%20Skills-green.svg)](https://agentskills.io/specification)
[![License: MIT](https://img.shields.io/badge/license-MIT-yellow.svg)](LICENSE)

`my-skills`는 직접 만든 [Agent Skills](https://agentskills.io/specification)를
관리하는 작은 CLI입니다. 스킬은 폴더 하나(레지스트리, Git 저장소)에 모아 두고,
my-skills가 그 폴더를 Claude Code, Codex 같은 에이전트에 연결합니다. 스킬을 한 번
고치면 모든 에이전트에 바로 반영됩니다.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/how-it-works-dark.png">
  <img alt="my-skills 동작 방식: Git 저장소인 레지스트리에서 스킬을 고치면 my-skills CLI가 Claude Code, Codex, Antigravity CLI에 링크로 연결합니다. 레지스트리를 비공개 원격 저장소에 push하면, 다른 기기에서는 git pull 때 hook이 그 기기의 에이전트를 갱신합니다. 손으로 고친 복사본은 drifted로 표시하고 덮어쓰지 않습니다." src="docs/images/how-it-works.png">
</picture>

- **스킬은 한곳에.** 스킬 하나는 `SKILL.md`가 든 폴더 하나입니다.
- **한 번 고치면 모두에 반영.** 에이전트에는 복사본이 아니라 원본으로 가는 링크가 걸립니다.
- **기기마다 같은 스킬.** 레지스트리를 비공개 Git 저장소에 올려 두면, 다른 기기에서는
  `git pull`만 하면 됩니다.

## CLI 설치

macOS·Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/Seosiju/my-skills/main/scripts/install.sh -o my-skills-install.sh
sh ./my-skills-install.sh
```

Windows(PowerShell):

```powershell
Invoke-WebRequest -Uri 'https://raw.githubusercontent.com/Seosiju/my-skills/main/scripts/install.ps1' -OutFile '.\my-skills-install.ps1'
.\my-skills-install.ps1 -AddToPath
```

설치 스크립트는 최신 릴리스를 받아 SHA-256을 확인한 뒤 `~/.local/bin`(Windows는
`%LOCALAPPDATA%\Programs\my-skills\bin`)에 설치합니다. 설치한 뒤에는 터미널을 새로
열고 `my-skills --version`으로 확인하세요. 나중에 업데이트할 때는 `my-skills update`를
실행합니다.

## 시작하기

레지스트리를 새로 만듭니다. 위치를 물어보며(기본값 `~/my-agent-skills`), Git 저장소와
기본 스킬 몇 개, Git hook을 함께 만들어 줍니다.

```bash
my-skills init-registry
my-skills sync --dry-run      # 무엇을 연결할지 미리 보기
my-skills sync                # 에이전트에 연결
```

다른 기기에 이미 레지스트리가 있다면 clone해서 연결합니다.

```bash
git clone <비공개-저장소-주소> ~/my-agent-skills
cd ~/my-agent-skills
my-skills bootstrap   # 스킬을 연결하고 Git hook을 설치
```

Windows PowerShell에서는 `~/my-agent-skills` 대신 `"$HOME/my-agent-skills"`를 쓰세요.
이 순서는 명령 없이 `my-skills`만 쳐도 다시 볼 수 있습니다.

## 자주 하는 일

새 스킬 추가: `new`가 `SKILL.md`를 만들고, 켜고, 이 기기의 에이전트에 바로 연결합니다.

```bash
my-skills new my-skill --description "언제 이 스킬을 쓸지 한 줄 설명"
# skills/my-skill/SKILL.md 편집 — 링크된 에이전트에 바로 반영
```

이미 만들어 둔 폴더나 에이전트 폴더 안의 스킬은 `my-skills import <폴더>`나
`my-skills import --from <호스트> --plan`으로 들여올 수 있습니다(새로 들여온
스킬도 기본적으로 켜지고 바로 연결됩니다. 원하지 않으면 `--disable`이나
`--no-sync`를 붙이세요).

지금 어떤 스킬이 어디에 연결돼 있는지 보기:

```bash
my-skills skills   # 스킬별로 에이전트마다 상태 표시
my-skills doctor   # 사용 중인 레지스트리와 문제가 있는지 확인
```

스킬을 끄고 반영하기:

```bash
my-skills disable my-skill
my-skills sync --dry-run      # 적용 전 미리 보기
my-skills sync
```

명령에 `--dry-run`을 붙이면 아무것도 바꾸지 않고 무엇을 할지만 보여 줍니다.
호스트 폴더에 로컬 수정이나 충돌이 있으면 `sync`가 멈추고 확인·해결 명령을 안내합니다.
`my-skills update` 이후에는 `my-skills seed status`나 `my-skills seed update --dry-run`으로
기본 스타터 스킬의 변경 사항을 확인하고 안전하게 갱신할 수 있습니다(직접 수정한 시드는
자동으로 덮어쓰지 않습니다).

스킬 보안은 레지스트리 소유자의 몫입니다. 자격 증명 유출을 점검하려면 gitleaks나 GitHub secret scanning 같은 전용 도구를 사용하세요.

## 여러 기기에서 같은 스킬 쓰기

레지스트리는 평범한 Git 저장소입니다. 비공개 원격 저장소에 push하고, 기기마다
clone한 폴더에서 `my-skills bootstrap`을 한 번 실행하세요. 이때 Git hook이 설치되고,
새 버전에서 hook이 늘면 다음 커밋이나 pull 때 빠진 hook이 채워집니다. 그러면:

- `git pull`만 하면 새 스킬은 연결되고, 바뀐 스킬은 갱신되고, 끈 스킬은 정리됩니다.
- 커밋할 때 스킬을 먼저 검사하므로, 깨진 스킬이 다른 기기로 넘어가지 않습니다.

## 지원하는 에이전트

| 에이전트 | 스킬 폴더 | 기본값 |
|---|---|---|
| Claude Code | `~/.claude/skills` | 켜짐 |
| Codex | `~/.agents/skills` | 켜짐 |
| Antigravity CLI(`agy`) | `~/.gemini/config/skills` | 꺼짐. `my-skills.toml`에서 켭니다 |

Windows에서는 링크 대신 디렉터리 junction을 씁니다. Antigravity CLI는 junction을
인식하지 못하므로 Windows에서는 복사로 연결합니다([방법](docs/reference.md#antigravity-cli-agy)).

## 왜 my-skills를 쓰나요?

기기 하나에서 스킬 하나만 쓴다면 파일 복사로도 충분합니다. 하지만 여러 코딩 에이전트나
여러 기기에서 `SKILL.md` 스킬을 함께 관리하기 시작하면 수동 방식은 금방 어긋납니다.

| 방식 | 단일 원본 관리 | 변경·충돌 감지 | `SKILL.md` 검증 | OS 호환 (macOS / Linux / Windows) | 여러 기기 동기화 |
|---|---|---|---|---|---|
| 에이전트 폴더마다 복사 | 아니오 (수정 시 어긋남) | 없음 | 없음 | 수동 | 수동 |
| 수동 `ln -s` / dotfiles 스크립트 | 예 | 없음 (링크 깨짐·덮어쓰기) | 없음 | Windows 별도 처리 필요 | 직접 스크립트 작성 |
| **my-skills** | 예 (Git 레지스트리 하나) | 예 (로컬 수정본 덮어쓰기 방지) | 예 (커밋 전 검사·`validate`) | 기본 지원 (symlink·junction·복사) | 기본 지원 (`git pull` hook) |

## 더 보기

- [참고 문서](docs/reference.md)(영문): 전체 명령, 링크와 복사, 레지스트리를 찾는 순서,
  안전장치, 비밀값 보관 위치
- [시스템 지도](docs/system-map.ko.md): 용어, 파일 위치, 연결 상태, 편집·커밋·sync 흐름, 코드 구조를
  그림으로 정리
- [기여 안내](CONTRIBUTING.md)(영문): 소스 빌드와 테스트
- [변경 기록](CHANGELOG.md)

## 라이선스

[MIT](LICENSE)
