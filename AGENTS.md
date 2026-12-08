# ImageSage repository instructions

## Release memory

- Read `docs/RELEASING.md` before changing installer configuration, preparing a
  release, or publishing.
- Preserve the shared XSage per-user installer contract. Do not switch to
  `perMachine` or Program Files unless the user explicitly reopens that product
  decision.
- Keep `src-tauri/installer.nsi`, the bundled `icons/icon.ico` resource, and the
  Windows GUI-subsystem attribute intact.
- `publish.ps1` builds and checks the installer; no manual installer check is
  needed. A local build is not authorization to publish. "Publish" from the
  user includes committing and pushing (the script pushes).
- Use `set-version.ps1` and `publish.ps1`; do not manually create release tags or
  GitHub releases.
- Inside those scripts, call `git`, `gh`, `npm`, and `cargo` only through the
  `Invoke-Native` helper. Windows PowerShell 5.1 otherwise aborts on harmless
  stderr output (see `docs/RELEASING.md`).
- The publish workflow intentionally deletes superseded releases only after the
  new release and its installer asset pass verification. It never deletes
  `model-*` releases; they hold the subject model.

## Development process

- Restart the dev app after runtime edits when needed for user testing.
- Do not start the dev app while an installed ImageSage is running; the
  single-instance plugin would route the launch to it. Stop it first.
- Stop the dev app with `.\kill-dev.ps1` (tree-kills `imagesage.exe` and frees
  Vite port 14410).
- All AI HTTP calls live in Rust: OpenAI GPT Image creates and edits images
  (`src-tauri/src/openai.rs`). The API key stays in Windows Credential Manager
  and never reaches the webview.
- Click to select runs locally through ONNX Runtime with SAM 2.1 in
  `src-tauri/src/sam.rs`. `src-tauri/src/models.rs` downloads the model on
  first use from this repo's `model-*` releases, which `publish.ps1` keeps;
  see `docs/RELEASING.md`.
- The optional local engine (`src-tauri/src/local.rs`) runs local models
  through stable-diffusion.cpp's `sd-server.exe`: Chroma1-HD for new images
  only, Z-Image-Turbo for fast new images only (guidance 1, so no negative
  prompt), and Qwen-Image-2.1 (or a merge such as Noct Q) for new images and,
  through Regenerate, edits of the selected layer into a new layer. It reads the user's own
  model files in place; see `docs/RELEASING.md`.
- Each local model has a LoRA list in Settings → Local (`loras`, with starting
  strengths; a Wan 2.2 entry also says low-noise or high-noise model). The
  prompt bar's LoRAs control and the video window (`src/components/LoraPicker.tsx`)
  set which of them the next images or clips use (`chosenLoras`, saved in the
  same settings file through `local_choose_loras`).
- Video is not a layer type. Edit → Animate Layer sends the selected layer to
  a second window (`src-tauri/src/video.rs`, `src/components/VideoWindow.tsx`),
  which makes a short WebM clip with Wan 2.2 through the engine's `vid_gen`
  route (`local_video` in `local.rs`). Clip size rules live in
  `src/editor/clipSize.ts` and are unit-tested.
- Another program can ask for local images with no window:
  `imagesage.exe --generate <request file>`. Chat Sage uses this. The request
  file and the answer lines are a contract with that program; read
  `docs/GENERATE-REQUESTS.md` before changing them.
- GPT Image size rules live in `src/editor/region.ts` and are unit-tested
  (`npm test`). Keep them free of DOM code.
- In managed Codex sessions, prefer process-local Git `safe.directory` variables
  documented in `docs/RELEASING.md`; never alter the user's global Git config.
- Help → Image Sage Help (F1) opens the help window (`src-tauri/src/help.rs`,
  `src/components/HelpWindow.tsx`). Chapters are in `src/help/chapters/`; add
  each one to `src/help/chapters.ts`. The pictures in `public/help/` are not
  made by hand: add a shot to `src/help/shots.ts`, then, with the dev app
  open, run `curl http://localhost:14410/__help-shots`. The dev app drives
  itself and writes the pictures. Run it again after a UI change. Keep each
  shot cropped to the part the text discusses, so the text can flow around it.
  `vite.config.ts` describes `__help-preview`, which checks a chapter's layout.
