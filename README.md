# flowtap

Drive Google Flow (`flow.google.com`) from Rust on your own Google account: session,
credits, uploads, Omni 1.2 Flash video edit, text/image/reference to video, Nano Banana
images (free), upscale and download. One crate, three faces:

- a library (`flowtap::Flow`, async, tokio) for the `mintlined` factory daemon;
- a CLI (`flowtap ...`, `--json` for scripts);
- an MCP server over stdio for Claude Code (`flowtap mcp`, `--no-spend` available).

How it works, in one paragraph: a Chromium-based browser (Brave Origin by default) runs on
flowtap's own profile and holds the Google session; it is headless unless a human must act.
Requests whose shape is known are sent directly to Flow's `batchexecute` RPCs with reqwest,
using the browser's live cookies and a reCAPTCHA token minted in the page. Shapes that were
never measured are learned once from your own request in Flow's UI (`flowtap capture`). Every
billable submit is written to a local SQLite ledger with an idempotency key before it leaves
the process, so a retry or a crash never pays twice.

## Install

```bash
cd ~/Work/saas/flowtap
cargo install --path .          # installs ~/.cargo/bin/flowtap
flowtap --version
```

Needs: Linux, a Chromium-based browser (default `/usr/bin/brave-origin`, set
`browser.executable` otherwise), a Secret Service (gnome-keyring / KWallet) for the source
browsers' cookie keys. No Chrome, Node or Python.

## First run

```bash
flowtap session ensure     # import a session, else open a sign-in window
flowtap doctor             # browser, session, balance, catalog, reCAPTCHA mint, shapes
flowtap credits
```

`session ensure` tries the sources in `session.sources` order and stops at the first one
Flow accepts:

1. `t3code`: cookies of the T3 Code integrated browser (`~/.config/t3code-v2/Partitions/*`);
2. `brave`: cookies of a Brave profile (default `.../Brave-Origin/Profile 2`);
3. `login`: a visible window on Google's sign-in page; sign in once, flowtap waits.

Import reads the source cookie database from a private read-only copy, decrypts `v10`/`v11`
values with the browser's key from the Secret Service (`application=brave`, `t3code`), keeps
only the Flow session domains (`.google.com`, `accounts.google.com`, `flow.google.com`,
`labs.google`), sets them in flowtap's profile, and verifies the session against Flow (app
shell + balance). A session Flow rejects is rolled back and the next source is tried. Cookie
values are never printed or logged; they live only in flowtap's browser profile, which Brave
encrypts with its Secret Service key. Single source: `flowtap session import brave`.

### One-time owner steps

These are the owner's to do; flowtap never does them on its own:

```bash
# 1. Flow's upload terms ("I hold the rights to what I upload"). Required before any upload.
flowtap session accept-upload-terms --i-own-the-rights

# 2. (Optional) re-learn the edit request shape if Flow changes it. flowtap ships the shape
#    measured on 2026-12-11; a captured one in templates/ wins over it.
#    Automatic, headless, nothing spent: flowtap uploads the clip and references, prepares
#    the edit in Flow's prompt bar (agent off, video, ingredients, aspect, 360p, prompt),
#    clicks Generate and cancels the request in the browser before it leaves.
flowtap capture --project <PROJECT_ID> --auto --clip clip.mp4 --ref face.png -p "same motion, ..."
#    Manual: a window opens on the project and you prepare and click Generate yourself;
#    flowtap cancels it (add --let-through to let that click render, billed and not ledgered).
flowtap capture --project <PROJECT_ID>
```

`capture --auto` refuses to save anything but an edit (`jIps6`), holds any other request that
carries a reCAPTCHA token, writes a screenshot to `templates/captures/` when a UI step does
not match, and keeps each captured request (token removed) there for audits.

Do the same capture for reference-to-video (`r2v`) if you need it: flowtap has no built-in
shape for it.

## Claude Code (MCP)

```bash
claude mcp add --scope user flowtap -- flowtap mcp             # all tools
claude mcp add --scope user flowtap-ro -- flowtap mcp --no-spend  # no spending tools
```

Tools: `session_status`, `session_ensure`, `session_import`, `credits`, `models`, `quote`,
`projects_list`, `project_create`, `media_list`, `upload`, `upscale` (free scales only with
`--no-spend`), `image` (Nano Banana; free-guarded, so also under `--no-spend`; `dry_run`
plans only), `download`, `job_status`, `job_list`, `job_resume`, `ledger`, and the spending
tools `edit`, `t2v`, `i2v`, `r2v` (not registered with `--no-spend`). The browser closes after
`browser.idle_close_s` of inactivity and restarts on the next call.

## CLI examples

```bash
flowtap credits                                 # balance and renewal (refresh_at, RFC 3339)
flowtap models --filter macaron_cookie_edit     # keys and credit price per tier
flowtap projects list
flowtap projects create "factory"
flowtap projects use <PROJECT_ID>               # default project from now on
flowtap media --project <PROJECT_ID>

# Plan first: shape, price, caps, uploads. Spends nothing.
flowtap edit clip.mp4 -p "same motion, a woman in her 30s, sunlit kitchen" --ref face.png --dry-run

# The factory's main call: keep the motion, swap person/background. 9:16, 360p, source length.
flowtap edit clip.mp4 -p "same motion, a woman in her 30s, sunlit kitchen" \
  --ref face.png --ref kitchen.jpg --out out/variant-01.mp4

flowtap t2v -p "a paper boat on a pond" --duration 6
flowtap i2v frame.png -p "slow push in" --duration 8
flowtap r2v --ref a.png --ref b.png -p "..." --duration 8     # after `capture`
flowtap t2v -p "..." --model veo-3.1-lite --resolution 720p

# Nano Banana images: free. The live catalog price must be 0 on your tier or nothing is sent.
flowtap image -p "a folded charcoal microfiber cloth on white marble" --aspect 1:1 --dry-run
flowtap image -p "the cloth from the reference on a glass shower shelf" --ref cloth.jpg \
  --aspect 9:16 --count 2 --size 4k --thinking medium --out out/cloth.jpg   # out/cloth-1.jpg, -2.jpg

flowtap upscale <JOB_OR_MEDIA_ID> --scale 1080p                 # free; also 720p, gif; 4k is billed (catalog price, tier 3)
flowtap download <JOB_OR_MEDIA_ID> --out clip.mp4

flowtap job list
flowtap job status <JOB_ID>
flowtap job resume                     # poll + download jobs left running (never resends)
flowtap ledger                         # spent today, caps, recent jobs
flowtap --json credits                 # {"ok":true,"result":{...}}
```

Errors print their kind, whether credits may have been spent (`charged: no|maybe`) and the
next step (`retry`, `wait`, `reconcile`, `fix_input`, `owner`). Exit codes: 2 input/config,
10 session, 11 owner action, 12 captcha refusal, 13 rate limit, 14 credits, 15 spend cap,
16 busy, 17 content refusal, 18 timeout, 19 indeterminate, 20 rejected/failed, 21 not found,
22 wire format changed.

## Library (mintlined)

```toml
[dependencies]
flowtap = { git = "https://github.com/PuntoyComaTech/flowtap", default-features = false }
```

```rust
let flow = flowtap::Flow::open(flowtap::Config::load(None)?).await?;
let plan = flow.plan(&flowtap::GenRequest::edit("clip.mp4", "same motion, ...")).await?;
let mut req = flowtap::GenRequest::edit("clip.mp4", "same motion, ...");
req.references = vec!["face.png".into()];
req.idempotency_key = Some(format!("variant-{id}")); // your own key: a retry never pays twice
let job = flow.generate(req).await?;                // upload, submit once, poll, download
let hd = flow.upscale(flowtap::UpscaleRequest { source: job.job_id, scale: flowtap::Scale::P1080, project: None, out: None }).await?;
let mut img = flowtap::ImageRequest::new("a woman in her 50s, plain wall, daylight"); // 9:16, Nano Banana 3
img.references = vec!["face.png".into()];
let made = flow.image(img).await?;               // free; refused unless the catalog says 0
let left = flow.credits().await?;                // .credits, .refresh_at_rfc3339 (renewal)
for (id, r) in flow.resume_all(true).await { /* after a restart */ }
```

`Flow` is `Send + Sync`; keep one per process and share it (`Arc`).

## Configuration

`~/.config/flowtap/config.toml` (all optional; `flowtap config show` prints the effective
values). Env overrides: `FLOWTAP_CONFIG`, `FLOWTAP_BROWSER`, `FLOWTAP_PROFILE_DIR`,
`FLOWTAP_DATA_DIR`, `FLOWTAP_PROJECT`, `FLOWTAP_MAX_CREDITS_PER_CALL`,
`FLOWTAP_MAX_CREDITS_PER_DAY`, `FLOWTAP_LOG` (e.g. `info`).

```toml
[browser]
executable = "/usr/bin/brave-origin"
profile_dir = "~/.local/share/flowtap/profile"
password_store = "gnome-libsecret"
idle_close_s = 600

[session]
sources = ["t3code", "brave", "login"]
t3code_dir = "~/.config/t3code-v2"
brave_profile_dir = "~/.config/BraveSoftware/Brave-Origin/Profile 2"

[flow]
transport = "http"          # or "page": send from inside the Flow page with fetch()
# default_project = "<uuid>"
# tier = 2                  # 1, 2 or 3; default: inferred from the balance read

[spend]
max_credits_per_call = 60   # --max-credits overrides per call
max_credits_per_day = 600
concurrency = 1             # generations at once, across every flowtap process

[poll]
initial_interval_s = 5.0
max_interval_s = 20.0
timeout_s = 900

[defaults]
aspect = "9:16"
resolution = "360p"
download_dir = "~/.local/share/flowtap/downloads"
```

Data lives in `~/.local/share/flowtap/`: `profile/` (the browser profile), `ledger.sqlite3`,
`templates/` (captured shapes), `locks/`, `downloads/`.

## Spend safety

- Price: Flow's model catalog (`HTrJv`, free read) per key and tier, and a per-second
  estimate (Omni: 1 credit/s at 360p, 3 at 720p, doubled for seconds 11-15); the higher
  wins. Edits are listed at 0 in the catalog and billed per second, so the estimate prices
  them. Keys missing from the catalog (or not offered on the tier) are refused before
  anything is sent.
- Caps: per call and per local day; the day counts every job that may have spent.
- Ledger first: the job row is `submitting` and durable before the request leaves. The same
  request (or the same `idempotency_key`) is never submitted twice: a finished one returns
  its result, one in flight is polled, one whose reply was lost is looked for in the project.
  Recording a job is one SQLite `BEGIN IMMEDIATE` transaction across processes; each new job
  carries a claim and only its holder can mark it submitting, and the day cap also counts
  jobs other callers are about to send.
- One generation at a time across every flowtap process by default (file locks).
- A refusal as "unusual activity" is unbilled: flowtap retries once from a fresh browser.
  Anything ambiguous after the send is `indeterminate` and is never resent.
- Balance read before (insufficient credits stop the call) and after (charged credits
  measured per job).

## Request shapes

| Request | RPC | Shape |
|---|---|---|
| Text to video, Omni 1.2 Flash / Veo 3.1 Lite | `YhhmEf` | measured |
| Image to video, Veo 3.1 Lite | `eb1hJf` | measured |
| Image to video, Omni 1.2 Flash | `eb1hJf` | unverified (capture, or `--allow-unverified-shape`) |
| Video edit, Omni 1.2 Flash | `jIps6` | measured (captured 2026-12-11, one billed edit accepted) |
| Reference to video | `MZZa6b` | capture needed |
| Image upload | `maseQ` | measured |
| Image generation, Nano Banana | `ogiZ0b` | measured (2026-12-11; free) |
| Video upload | Flow's own uploader (UI) | measured flow, UI driven |
| Upscale 1080p / 720p, GIF | `p0UkFb`, `QZasKb` | measured |
| Credits, catalog, projects, media, poll, result | reads | measured |

"Measured" shapes were measured live by gflow-cli (see NOTICE) and checked here against the
live catalog. A captured shape is stored in `~/.local/share/flowtap/templates/` and wins over
the built-in one.

## Limits and known issues

- Accounts that Flow serves on `labs.google` instead of `flow.google.com` are detected and
  refused; only `flow.google.com` is driven.
- The account tier is inferred from the balance read (`plan_codes[2]`); set `flow.tier` if
  it is wrong. Tier 1 accounts edit with the `macaron_cookie_edit_entry` key; 1080p upscale
  and clips over 10 s are not offered on tier 1.
- Flow keeps 5 reference images per edit (more are silently dropped by Flow), 7 for Omni r2v,
  3 for Veo Lite r2v.
- The edit request carries the clip's span: `[seconds, nanos]` as Flow lists the clip and an
  end frame counted at 30 fps (measured on 30 fps clips: 6.1 s -> 183, 10 s -> 300).
- Image aspects: 1:1, 9:16 and 16:9 are measured (Flow's UI offers more). Only Nano Banana 3
  was measured; 2.1, 2 Lite and Pro use the same shape and the free-price guard.
- `capture --auto` drives Flow's desktop layout with class and icon selectors (no visible
  labels, so the account language does not matter); a Flow redesign shows up as a `ui`
  error with a screenshot.
- Video upload drives Flow's toolbar uploader in the page; a UI change there shows up as a
  `ui` error. The upload is cached per file and project.
- Google may ask the account to "confirm it's you"; flowtap then reports a session error and
  the owner runs `flowtap session login`.
- One flowtap process owns a browser profile at a time (others wait up to 2 minutes, then
  report `busy`). If the MCP server and the factory daemon run side by side, give one of them
  its own profile (`FLOWTAP_PROFILE_DIR=... flowtap session ensure`), or let the MCP server's
  browser idle out (`browser.idle_close_s`).
- Batchexecute RPC ids and payloads are private and change without notice; `flowtap doctor`
  and `flowtap capture` are the tools to notice and recover.
