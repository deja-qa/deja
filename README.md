<h1 align="center">Déjà</h1>

<p align="center">
Explore an app once with an AI model. Replay the test later with no model at all.<br>
Déjà (formerly WalkCache) turns one verified run into a Maestro test that you own.
</p>

<p align="center">
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/License-Apache%202.0-blue.svg"/></a>
  <a href="https://github.com/seankim-android/deja/actions/workflows/portable-checks.yml"><img alt="Portable checks" src="https://github.com/seankim-android/deja/actions/workflows/portable-checks.yml/badge.svg"/></a>
  <img alt="Kimi K3.1 Pro" src="https://img.shields.io/badge/Kimi-K3.1%20Pro-black.svg"/>
  <img alt="Cerebras" src="https://img.shields.io/badge/Cerebras-inference-orange.svg"/>
  <img alt="OpenClaw" src="https://img.shields.io/badge/OpenClaw-agent-red.svg"/>
  <img alt="Maestro 2.12" src="https://img.shields.io/badge/Maestro-2.12-purple.svg"/>
</p>

<p align="center"><img src="demo/deja-preview.gif" width="80%"/></p>

<p align="center">All four steps, sped up 1.5x and silent. The full narrated demo is 55 s (link below). Built for the Cerebras x Kimi K3.1 Pro x OpenClaw hackathon (Nov 2026).</p>

<p align="center">Watch the full demo: <a href="demo/deja-demo.mp4">demo/deja-demo.mp4</a> · <a href="https://x.com/kssc0112/status/2124667198837059953">X post</a> · <a href="https://www.reddit.com/r/Cerebras/comments/1y34xuv/i_made_kimi_k31_pro_on_cerebras_test_my_app_once/">r/cerebras post</a> · <a href="https://discord.com/channels/1085960591052644463/1574227471706886236">Discord post</a></p>

## How it works

1. **Explore once.** Kimi K3.1 Pro on Cerebras drives the app through OpenClaw and Maestro. It writes a Maestro YAML test.
2. **Verify.** Déjà runs the YAML again on its own. It saves the test only if every check passes.
3. **Replay.** Later runs replay the saved YAML with zero model calls. A changed selector gets one small, scoped repair. A real product bug still fails.

```mermaid
flowchart LR
  A[Explore with Kimi] --> B[Maestro YAML]
  B --> C{Verify: all checks pass?}
  C -- no --> X[Reject]
  C -- yes --> D[Saved test]
  D --> E[Replay, 0 model calls]
  E -- selector changed --> F[One scoped repair]
  F --> C
  E -- product bug --> G[Fail]
```

## Bring your own model

Kimi K3.1 Pro on Cerebras is the default, but the model is a setting. Cold exploration runs through OpenClaw, so you can point Déjà at any model that has an OpenAI-compatible chat API with tool calls. Set two fields in `deja.config.json`:

```json
{
  "openClawModel": "cerebras/moonshotai-kimi-k3.1-pro-trial",
  "openClawBaseUrl": "https://api.cerebras.ai/v1"
}
```

`openClawModel` is `provider/model`, and `openClawBaseUrl` must be an `https://` URL. OpenClaw reads the provider key from its own settings, so Déjà never stores it. Replay never needs a model, so changing the model only changes how a test is first learned. We have only measured Kimi K3.1 Pro on Cerebras. Other models should work but are not tested yet.

## Use cases

- **Nightly regression runs.** Learn the main flows once. Then run them every night in CI with 0 model calls and no model bill.
- **Smoke tests on every pull request.** Replay sign-in and checkout on each PR. The model is only called again when a flow is new.
- **Small UI changes.** When a button ID changes, Déjà makes one scoped fix and shows the diff, so a rename does not break the suite.
- **Guarding real bugs.** A wrong price or a missing order still fails the test. Déjà never repairs a product bug into a pass.
- **Agent frameworks.** An agent can learn a UI walk once and reuse it as a plain Maestro file, which any team can read and run without Déjà.

Today, learning and repair work on Android only. Chromium and iOS can replay a saved test. See [Limits](#limits).

## Results

All numbers come from the saved run reports in `demo/live-evidence/`.

<p align="center"><img src="docs/results-chart.svg" alt="Bar charts of model calls and duration per run: Android cold explore 13 calls, 97.9 s; Android warm replay 0 calls, 26.1 s; Android stale selector repair 0 calls, 66.9 s; Chromium warm replay 0 calls, 36.6 s" width="100%"/></p>

| Run | Evidence file | Outcome | Model calls | Assertions | Duration |
| --- | --- | --- | --- | --- | --- |
| Android cold explore | `android/cold-run-report.json` | cold-recorded | 13 | 14 | 97.9 s |
| Android warm replay | `android/warm-run-report.json` | passed (cache hit) | 0 | 14 | 26.1 s |
| Android stale selector repair | `android/stale-repair-run-report.json` | repaired (1 repair) | 0 | 12 | 66.9 s (repair step) |
| Chromium warm replay | `chromium/run-run-report.json` | passed (cache hit) | 0 | 12 | 36.6 s |

Warm replay removes model calls. Maestro itself still takes time to run.

## Quick start

Déjà is not on npm yet, so you run the CLI from a clone. You need Bun 1.4 or newer, `adb`, Maestro 2.12.0 on `PATH`, and a running Android emulator with your app's debug APK built.

**1. Install the CLI.**

```sh
git clone https://github.com/seankim-android/deja.git
cd deja && bun install
alias deja="bun $PWD/apps/cli/deja.ts"
```

**2. Add `deja.config.json` to your app's root.**

```json
{
  "workspaceRoot": ".",
  "appId": "com.example.myapp",
  "platform": "android",
  "buildPath": "app/build/outputs/apk/debug/app-debug.apk",
  "device": "emulator-5554",
  "openClawModel": "cerebras/moonshotai-kimi-k3.1-pro-trial",
  "openClawBaseUrl": "https://api.cerebras.ai/v1",
  "explorationTimeoutSeconds": 900,
  "verificationTimeoutMs": 120000,
  "fixtureCredentials": []
}
```

Set `appId`, `buildPath` and `device` to match your app. Déjà fingerprints the APK at `buildPath`, so a new build is a new cache key. Put test-only logins in `fixtureCredentials` as `{ "label": "...", "value": "..." }`. Déjà hides these values in its output. Never put real user credentials there.

**3. Save your first test.** From your app's root, give Déjà a Maestro flow you wrote. It runs the flow and saves it only if every step passes.

```sh
deja remember login --flow flows/login.yaml
```

To let a model write the flow instead, set up OpenClaw with your provider key. Then copy [`scripts/maestro-mcp-proxy.ts`](spikes/001-android-deja/scripts/maestro-mcp-proxy.ts) into your app's `scripts/` folder and run `deja explore login`.

**4. Replay it.** Expect `Cache status: hit` and `Model calls: 0`.

```sh
deja run login
deja list
```

Saved tests live in `.deja/` in your app's root. All config fields are in [docs/REFERENCE.md](docs/REFERENCE.md#configuration).

### Try the demo app

The repo ships a small Android checkout app with a reviewed flow. This path needs no model credentials. It also needs OpenJDK 21 and an API 34 emulator.

```sh
cd spikes/001-android-deja
. ./scripts/env.sh

adb devices
./gradlew clean :app:assembleDebug
adb -s emulator-5554 install -r -g app/build/outputs/apk/debug/app-debug.apk
sh scripts/fixture-mode.sh stable

# Verify reviewed YAML, then save it.
bun ../../apps/cli/deja.ts remember checkout \
  --flow flows/repaired-checkout.yaml --config deja.config.json

# Replay it. Expect: Cache status: hit, Model calls: 0.
bun ../../apps/cli/deja.ts run checkout --config deja.config.json
```

For cold exploration, set up OpenClaw with a Cerebras credential. Then run `explore checkout`. If you already have a `.deja` folder, move it aside first. More steps are in [docs/REFERENCE.md](docs/REFERENCE.md).

## CLI

| Command | What it does |
| --- | --- |
| `explore <goal>` | Explore on Android, verify the result, and save it if it passes. |
| `run <goal>` | Replay a saved test. Explore on a miss. Repair a stale selector once. |
| `remember <goal> --flow <file>` | Verify your own YAML and save it if it passes. |
| `list` | Show saved tests. No model is used. |
| `inspect <report>` | Print a saved, redacted run report. |

Options, config fields and exit codes are in [docs/REFERENCE.md](docs/REFERENCE.md).

## Tech stack

- Bun and TypeScript
- OpenClaw
- Kimi K3.1 Pro on Cerebras (`moonshotai-kimi-k3.1-pro-trial`)
- Maestro 2.12
- MCP SDK
- React viewer (read-only, optional)

## Limits

| Platform | What works | What does not |
| --- | --- | --- |
| Android emulator (API 34) | Cold exploration, replay, and one scoped selector repair. | Other repairs, real devices, other Android versions. |
| Web (Chromium, Maestro Web beta) | Replay of reviewed YAML. | Cold exploration and repair. |
| iOS (iPhone 17 simulator) | Replay of reviewed YAML. | Cold exploration and repair. |

We do not claim a speedup. See [docs/REFERENCE.md](docs/REFERENCE.md) for the full support matrix.

## Roadmap

- Publish the packages to npm so other projects can install Déjà as a library.
- Add a GitHub Action for CI replay and an MCP server so agents can call `run`.
- Later: cold exploration on iOS and Web, more repair policies, and a hosted cache.

## License

[Apache-2.0](LICENSE)
