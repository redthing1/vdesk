---
name: vdesk
description: Operate a vdesk graphical Linux desktop with exact screenshots, structured input, files, processes, and optional human help. Use for GUI applications exposed through vdesk; prefer a semantic application tool when one exists.
---

# Use vdesk

Treat the desktop as persistent external state. Begin with:

```sh
vdesk capabilities
vdesk see --output /tmp/vdesk.png --include-cursor
```

Inspect the original PNG. Its integer coordinates start at `(0,0)` in the
top-left; never derive coordinates from a resized preview. For dense UIs, zoom
with `vdesk see --region X,Y,W,H` or `--window WINDOW_ID`, and add the reported
region `(x,y)` origin back to get desktop click coordinates.

Use `click`, `move`, `drag`, `scroll` (`dy > 0` down, optional `--at X,Y`),
`type`, `key`, or `wait`. Pass `--output PATH` on an action or `vdesk batch -`
to capture the post-action screenshot in the same call. Prefer short coherent
batches (see `vdesk batch --help` for all action types):

```sh
vdesk batch - --output /tmp/vdesk.png <<'JSON'
{"actions": [
  {"type": "click", "x": 640, "y": 400},
  {"type": "type_text", "text": "hello"},
  {"type": "wait", "duration_ms": 300},
  {"type": "key_press", "keys": ["Enter"]}
]}
JSON
```

When retrying a batch, include a stable `request_id` and reuse the exact JSON.
Pass `--expected-input-generation` when avoiding races, and after a stale-input
error or `interference_detected`, observe before acting again.

Use structured context when helpful:

- `vdesk windows` and `vdesk a11y --active` supplement vision with exact
  `@(cx,cy WxH)` control centers and the focused element.
- `vdesk launch PROGRAM ARGS...` starts a GUI application.
- `vdesk process` runs explicit argv and exposes status and bounded output; it
  does not imply a shell.
- `vdesk import LOCAL workspace/RELATIVE` and `vdesk export` move bytes between
  client and desktop. Browser downloads land in `downloads/`. Treat downloads
  as untrusted.

Unicode typing uses a verified clipboard paste and leaves the text on the
desktop clipboard. ASCII typing is direct and preserves newlines.

A person can use `vdesk view` on a managed desktop without a handoff step. For
an embedded desktop, the host passes the environment's ordinary exec vector,
for example `vdesk view -- mim exec -i work -- vdesk rfb-stdio`.

From a sibling agent container, use the mounted client and descriptor. Inside
an embedded sandbox, run the same CLI normally; it discovers the local runtime.
Check `capabilities` before using files or managed processes because embedded
runtimes expose them only when scoped roots were configured. If the task needs
GPU rendering, require `hardware_acceleration: true`; device visibility alone
is not proof. Do not seek an engine socket, raw VNC, host display, or a new
shared host path.

Action delivery is not task success. Verify the resulting pixels, structured
state, process result, or exported file.
