# Déjà local run viewer

An optional, read-only UI for local run reports. It never runs exploration, replay, repair, or a model.
The headless CLI remains fully functional when this viewer is stopped.

```sh
# from the repository root
bun run dev
```

Open `http://127.0.0.1:4173/`. The fixture gallery links `?fixture=cold`, `warm`, `repair`, and
`regression` use deterministic fixture data only and do not read workspace files. Workspace reports
come from `.deja/reports/` under `DEJA_WORKSPACE`. The root `dev` script defaults it to the repository
root. Set it yourself to view another workspace, for example
`DEJA_WORKSPACE=$PWD/spikes/001-android-deja bun run dev`.

The Vite middleware exposes only three local `GET` endpoints: run index, validation history, and
report-declared artifacts. It has no command or write endpoint. YAML, JSON, text, and diff paths must
be declared by a valid report, stay under `.deja`, pass canonical-path/symlink checks, and avoid
credential-like names. Raw logs are not viewable. Responses are independently redacted.

Run the focused tests with:

```sh
bun test apps/viewer
```

CLI fallback (from a configured fixture workspace):

```sh
bun ../../apps/cli/deja.ts list --config deja.config.json
bun ../../apps/cli/deja.ts inspect .deja/reports/latest.json --config deja.config.json
```
