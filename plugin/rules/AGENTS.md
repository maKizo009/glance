# Desktop Automation Rules (Glance)

- **Structured-first perception**: Always prefer `windows`, `observe(diff=true)`, and `find` over `capture`. Never call `capture` in a loop; reserve screenshots strictly for visual verification or opaque canvas/graphic targets when UIA + local OCR cannot identify the element.
- **Prefer semantic IDs and batched steps**: Target elements by their stable ID (`e*` / `o*`) and batch multi-step interactions inside a single `act(steps=[...])` call to minimize latency and tokens.
- **Respect human abort**: If `act` reports `aborted=true` (real human mouse/keyboard input detected), stop immediately and hand control back to the user.
- **Confirm sensitive or irreversible actions**: Always ask the user for explicit confirmation before executing desktop actions that send messages/emails, complete purchases/transfers, delete files/data, or change OS/security settings.
- **Never handle credentials in chat**: Never ask the user to paste passwords or passphrases into chat. For password-protected elevated app access, instruct the user to run `glance-cli unlock` in their own terminal.
- **Respect hard denylist & UIPI**: Never attempt to bypass hard-blocked windows (Antigravity itself, UAC, Windows Credential UI, Lock Screen) or Windows UIPI restrictions.
