---
name: browser-use
description: "Use when opening, navigating, inspecting, clicking, typing, filling, screenshotting, or verifying web pages and local HTTP targets (localhost, 127.0.0.1, ::1). Prefer this over computer control for anything inside a web page."
---

# Browser automation (Chiron)

Use the built-in `browser_*` tools. They are Playwright-backed and each
tenant/user gets an isolated browser context.

## Workflow

1. `browser_tab_list` — inspect existing tabs; `browser_tab_create(url)` if needed.
2. `browser_navigate(url)` — open the target (local dev URLs are allowed).
3. `browser_get_state` / `browser_read(selector)` — read the rendered page, not `curl`.
4. `browser_click(selector)` / `browser_type(selector, text)` — interact.
5. `browser_screenshot(full_page=...)` — visual verification when layout matters.
6. `browser_scroll(direction, amount)` — reach lazy-loaded content.

## Rules

- Never use `shell_exec` + `curl` for a page the model should see rendered.
- Do not type credentials or payment data unless the user explicitly asks.
- Prefer a specific CSS selector; after actions, re-read state to confirm.
- If the browser is unavailable, report the exact error; do not claim success.
- Browser actions are `external` level and may require user approval.
