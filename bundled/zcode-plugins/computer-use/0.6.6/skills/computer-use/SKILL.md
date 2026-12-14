---
name: computer-use
description: "Use when a task needs a native Windows desktop app's own UI or the OS. For anything inside a web page, use browser-use instead."
---

# Computer control (Windows, UIA)

Use the built-in `computer_*` tools. They are accessibility-first and only work
on Windows.

## Workflow

1. `computer_list_windows` — find the target window by name.
2. `computer_get_app_state(window, depth=4)` — inspect the UIA tree.
3. Act on a control by `name` or `automation_id`:
   - `computer_click(window, name=...)`
   - `computer_set_value(window, name=..., value=...)`
   - `computer_type(window, name=..., text=...)`
   - `computer_key(keys=...)` / `computer_scroll(window, direction=...)`
4. Re-observe with `computer_get_app_state` (or `computer_screenshot` for canvas apps).

## Rules

- Prefer browser tools for web content.
- Prefer a semantic control over coordinates; use `x/y` only for canvas/games.
- Do not operate credential stores, banking, or password managers unless the user
  explicitly asks and the session is not `credential=isolated`.
- Every action is `external` level (approval + secondary validation).
- If a window/control is not found, report it; never guess a click.
