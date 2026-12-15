# Data-plane protocol

The CLI is the normal interface. `--json` exposes stable responses for agents
and scripts, while `vdesk capabilities` reports the operations and limits of the
running service.

Protocol v2 uses authenticated HTTP under `/v2/` with strict JSON request and
response bodies. Screenshots are separate lossless PNG resources. Unknown JSON
fields, invalid coordinates, oversized payloads, and unbalanced held input are
rejected before execution.

## Observation loop

```sh
vdesk --json capabilities
vdesk --json see --output desktop.png --include-cursor
vdesk --json see --region 100,80,640,480 --output crop.png
vdesk --json see --window WINDOW_ID --output window.png
```

The observation response correlates `desktop.png` with:

- `runtime_generation`, which changes when the container is replaced;
- `observation_id`, which increases for every capture;
- `input_generation`, which increases when input reaches the desktop;
- exact `geometry`, timestamp, cursor, active window (when an application
  window is focused), content length, and SHA-256;
- optional crop `region` (present when capturing a subregion), coordinate
  space, and whether the cursor is included in the PNG.

Coordinates are integer framebuffer pixels. `(0,0)` is the top-left pixel and
`(width-1,height-1)` is the bottom-right pixel. For cropped captures, add
`(region.x, region.y)` to image-local coordinates to obtain desktop
coordinates. Always use the original PNG rather than a scaled preview.

## Actions

Simple CLI operations create one-action batches (using `observe: "none"` unless
`--output PATH` is given):

```sh
vdesk click 640 400 --mod SHIFT --output after.png
vdesk type 'hello'
vdesk key CTRL+S
vdesk scroll 0 6 --at 640,400
```

Positive `dx` scrolls right and positive `dy` scrolls down.

For a coherent sequence, pass a batch file or `-` for stdin:

```json
{
  "request_id": "save-document-1",
  "expected_input_generation": 12,
  "actions": [
    { "type": "click", "x": 640, "y": 400, "modifiers": ["CTRL"] },
    { "type": "scroll", "dx": 0, "dy": -5, "at": { "x": 640, "y": 400 } },
    { "type": "type_text", "text": "hello" },
    { "type": "key_press", "keys": ["CTRL", "S"] }
  ],
  "observe": "final"
}
```

```sh
vdesk --json batch actions.json --output after.png
vdesk batch - --output after.png < actions.json
```

Only `actions` is required; `request_id`, `expected_input_generation`,
`stop_on_error` (default `true`), and `observe` (default `none`; `--output`
captures `final` when `observe` is `none`) are optional. Supported action
families are `move`, `click` (optional `modifiers`), `mouse_down`, `mouse_up`,
`drag` (optional `modifiers`), `scroll` (optional `at` point), `type_text`,
`key_press`, `key_down`, `key_up`, `hold`, and `wait`. `observe` is `none`,
`final`, or `each`. Common key aliases (`Enter`, `Esc`, `Backspace`, `PageUp`,
`ArrowLeft`, `F1`–`F24`, `Ctrl`/`Alt`/`Shift`/`Super`) are normalized to
canonical X11 keysyms; unknown keysyms fail loudly.

A batch is serialized with all other data-plane input. Its result distinguishes
attempted delivery from task success, includes per-action errors, records input
generation before and after execution, and reports detected interference. At
most 64 actions execute in one batch.

`request_id` provides bounded idempotency. A retry with the same ID and identical
body receives the first result. Reusing an ID with a different body is an error.

## Structured desktop context

```sh
vdesk --json windows
vdesk windows --focus WINDOW_ID
vdesk a11y --active
vdesk --json a11y
vdesk clipboard get
vdesk clipboard set 'text'
```

`GET /v2/accessibility` accepts `?scope=all` (default, active application
walked first) or `?scope=active` (only the active application). Snapshots prune
hidden subtrees and empty structural wrappers; human output renders an indented
tree with clickable `@(cx,cy WxH)` centers and a `focused:` summary. Window and
AT-SPI data supplement the screenshot. They are not guaranteed to represent
custom, canvas, or inaccessible controls, so pixels remain the source of truth.

Direct ASCII typing uses keyboard events (with explicit `Return` for newlines).
Text that cannot be typed reliably through the active X11 layout is written to
the clipboard and pasted, then verified; that path intentionally leaves the
text in the clipboard.

## Applications and processes

```sh
vdesk launch mousepad
vdesk --json process start --cwd workspace -- python3 task.py
vdesk process wait PROCESS_ID --timeout 30s
vdesk process output PROCESS_ID
vdesk process kill PROCESS_ID
```

Both launch paths accept explicit argv. Managed processes additionally expose
status, exit code, and bounded combined output. No command is reparsed through a
shell.

## Files

```sh
vdesk import ./input.pdf workspace/input.pdf
vdesk export downloads/result.pdf ./result.pdf
```

Remote paths must begin with `workspace/` or `downloads/`. The service normalizes
the relative path, refuses traversal and symlinks, bounds payload size, and
returns byte count and SHA-256 metadata. Local exports are replaced atomically.

## Authentication and errors

Every `/v2` endpoint requires the session data token. Viewer WebSocket access
uses a separate viewer token. Errors use one JSON envelope with a stable code,
message, and retryability flag. Secrets are excluded from normal status and JSON
output.

The endpoint list is intentionally narrow: health, capabilities, observations,
images, actions, windows, accessibility, clipboard, launch, processes, and files.
It does not expose container lifecycle or arbitrary shell execution.

## Deployment independence

Protocol v2 is identical in managed and embedded deployments. A client
descriptor carries only an endpoint, data token, session identity, geometry,
and runtime generation; it never carries an engine kind, container name,
machine name, host path, lifecycle credential, or viewer credential.

`hardware_acceleration`, `files`, and `process` in the capabilities response
are deployment facts. `hardware_acceleration` means the X server exposes DRI3;
it does not claim that a particular application used the GPU successfully.
`files` and `process` are `false` when an embedded runtime has no explicit
workspace/download roots, and those endpoints return `capability_unavailable`.
Clients must inspect capabilities instead of assuming the managed image's
`/workspace` and `/downloads` convention.

The embedded `rfb-stdio` command is a viewer transport, not a data-plane
endpoint or protocol extension. It validates the local runtime and connects to
one fixed private RFB address. The public HTTP/JSON contract remains unchanged.
