# ADR-008 Game UI and future convergence

**Accepted on 2026-11-24, amended for the hostless Fret runtime**

`nara_ui` mounts retained Fret documents on the game thread. Fret owns layout, text, interaction,
and paint. Nara owns ECS binding, window input and IME, Cook, and the render-pass lifecycle. Game
features use the five hostless Fret crates. The editor owns its native host and windowing.

Window and image overlays load final color with `LoadOp::Load`. World-space panels can read the
current 3D view's reverse-Z depth. Publish window input geometry and IME state after the matching
frame presents. Preserve input that the UI leaves unconsumed for game action mapping.

Cook packages the document, its imported templates, and typed links to resources. A development
mount reuses the same importers and patches the retained tree after resource validation.

Consider running the editor on `nara_ui` only after it demonstrates all five capabilities:

1. Multilingual bidirectional and CJK text editing with IME preedit.
2. 10,000-row virtual lists at 120 FPS with stable scrolling and keyboard focus.
3. Viewport-aware popups and menus with nested focus management.
4. Incremental AccessKit tree synchronization.
5. Native floating windows and mixed-DPI behavior at least as capable as the Open-GPUI shell.
