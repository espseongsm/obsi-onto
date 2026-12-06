# Obsi Onto — Product Requirements and Technical Specification

Updated: **2026-12-04** · Status: **early development preview**

This document describes the current implementation, configuration, technical boundaries, and validation. The [README](README.md) is the short English guide for installation and everyday use. Historical decisions and completed checks are recorded in the [development log](daily-development-report.md).

## 1. Product scope

Obsi Onto is a local, single-user application for asking questions about an Obsidian vault and inspecting the original evidence and explicit relationships behind the result.

| Requirement | Current behavior |
|---|---|
| Read-only originals | Index local Markdown files without modifying them or inserting IDs. |
| Vault-first onboarding | Ask for a vault before showing chat, suggestions, or knowledge search. A fictional sample vault is available. |
| Useful without an LLM | Return verified excerpts, source tiles, and knowledge graphs without a generation key. |
| Traceable answers | Attach valid source IDs to generated sentences and retain paths, lines, hashes, dates, and revisions. |
| Follow-up conversations | Store chats and retrieve fresh evidence for each question. |
| Source-based clarification | Show possible conflicts and collect clarification scoped to the current answer. |
| Knowledge exploration | Show a bounded ready-note overview, answer evidence, and reviewed relationships in 3D; search omitted records. |
| Incremental updates | Process file changes and recover missed changes through metadata reconciliation. |
| English defaults | Use English UI and newly generated prose; preserve original user content and quotations. |

The supported deployment target is a computer controlled by one user, currently tested on macOS. Global distribution of an English interface does not imply a public server or multi-user hosting mode.

The app explains recorded thoughts in their original context. A recording date is not an event date, a plan is not completed work, an investment thesis is not a trade, and an old note is not automatically the user's current position.

Out of scope: autonomous note editing, external browsing, trading, exhaustive contradiction detection, automatic quantity/price extraction, arbitrary property-mapping UI, and reconstruction of overwritten pre-index content. General `revises` and `citesAsEvidence` mappings remain follow-up work.

## 2. System architecture

| Layer | Implementation |
|---|---|
| Runtime and entry point | Rust (edition 2024); one `obsi-onto` binary; short `src/main.rs` entry point |
| Local HTTP server | `tiny_http`, bound to `127.0.0.1` |
| Storage and text search | SQLite, FTS5, persistent conversations and answer snapshots |
| Semantic search | `sqlite-vec` 0.1.6; by default the fastembed ONNX model files, run locally with ONNX Runtime |
| Relationships | In-process RDF projection; direct checks of the shapes in `ontology/shapes.ttl` |
| File notifications | `notify` (FSEvents on macOS, inotify on Linux) plus periodic metadata reconciliation |
| Optional generation | OpenAI-compatible `/chat/completions` JSON API |
| Browser interface | Local HTML/CSS/JavaScript; bundled Three.js and OrbitControls |

Rust dependencies are locked in `Cargo.lock`; graph-build dependencies are locked in `package-lock.json`. Node.js is needed for graph development and tests, not normal app use.

```mermaid
flowchart LR
  VAULT[Read-only Markdown vault] --> PARSE[Safe parsing and source locations]
  PARSE --> DB[(SQLite published revisions)]
  DB --> TEXT[FTS5 text search]
  DB --> VECTOR[Local embeddings and sqlite-vec]
  DB --> RDF[RDF relationships and shape checks]
  QUESTION[Question and filters] --> SEARCH[Scoped retrieval and rank fusion]
  TEXT --> SEARCH
  VECTOR --> SEARCH
  RDF --> SEARCH
  SEARCH --> VERIFY[Verify files, lines, hashes and revisions]
  VERIFY --> COMPARE[Compare possible conflicts]
  COMPARE --> CLARIFY[Clarify when needed]
  CLARIFY --> ANSWER[Source excerpts or optional cited generation]
  ANSWER --> CHECK[Revalidate sources, cancellation and vault epoch]
  CHECK --> SAVE[(Atomic answer and evidence snapshot)]
  SAVE --> UI[Chat, source tiles and 3D evidence]
```

The workflow is implemented in Rust. It does not use LangGraph or a separate Agent SDK. The model has no autonomous tools. Note text is data, and instructions embedded in notes are not executable commands.

Detailed module and lifecycle diagrams: [architecture](https://github.com/espseongsm/obsi-onto/blob/5897a1846c19d949fada7802115c3f7fd669123a/docs/architecture.md).

## 3. Inputs and ontology

### Files and dates

- Connect one local or iCloud vault by folder path. The operating system handles iCloud synchronization; the app reads files available on this computer.
- Read regular `.md` files only. Exclude `.obsidian`, `.git`, `.trash`, symbolic links, and user-defined vault-relative paths or patterns.
- Split content by headings and paragraphs. Parse bounded YAML/JSON frontmatter, wikilinks, internal Markdown links, heading/block targets, aliases, tags, and source locations.
- Resolve links by paths and names without arbitrarily choosing between ambiguous notes. Report unresolved or ambiguous links in index quality.
- Use titles, tags, and explicit `domain` values for `work`, `investment`, and `personal` scopes. A passage may belong to multiple scopes; `all` includes unclassified content.
- Map frontmatter `topics`, `project`, `company`, and `people` to explicit topics.
- Use `date: YYYY-MM-DD`, or the enabled `YYYY-MM-DD.md` filename rule, as the recording date. Keep modification time and explicitly recorded event dates separate. Missing dates stay unknown.
- Store external URLs as unverified source identifiers. The app does not fetch their contents.

### Entity and relationship contract

| Entity | Meaning |
|---|---|
| Vault / Note | Selected vault and Markdown file, with stable internal ID, current path, aliases, content hash, and revision |
| Section | Citeable passage with a heading, original text, and start/end lines |
| Topic / Tag | Explicit subject or Obsidian tag |
| Claim | Reviewed opinion, decision, principle, or thesis supported by a source quote |
| Activity | Reviewed recorded activity, with planned/completed/unknown state and explicit event date when available |
| Source / Relation | External source identifier or relationship with provenance |

Explicit links and metadata are available without generation. Optional model extraction creates candidates from selected passages; candidates enter confirmed relationship retrieval only after review. Source names and consecutive quotes must occur in the supplied evidence. Reviewed candidates become invalid when their supporting passage or context changes; independently supported reviews are retained.

Extraction is limited to Claim or Activity candidates. Event dates require an ISO date in the quoted source; activity state is planned, completed, or unknown. These fields do not infer an event from a recording date.

Similarity, graph distance, and knowledge-area colors do not create factual relationships. SHACL validates structure and provenance, not the truth or causality of a claim.

Internal IDs are separate from paths. Confirmed moves or renames preserve IDs; ambiguous identity matches are not automatically merged. No IDs are written into original notes.

## 4. Indexing and storage

SQLite is the source of published note and passage revisions. FTS, vectors, evidence, and the RDF projection share passage IDs and source versions. Results must not mix a new source with stale vectors or relationships.

| Trigger | Behavior |
|---|---|
| Initial connection | Index readable Markdown files after applying exclusions |
| Create, edit, move, or delete | Coalesce events; process affected files after a default 2-second settling delay |
| Same-content save | Reuse unchanged embedding inputs; update source-location metadata as needed |
| Start or resume | Reconcile paths, sizes, modification times, and available file identities |
| Periodic reconciliation | Compare metadata when idle, by default every 30 minutes |
| Refresh now | Reconcile metadata and process changes |
| Deep scan | Compare readable content hashes and reuse unchanged embeddings |
| Read/download/permission failure | Retain retry state, exclude unready notes from current answers, and avoid treating failures as deletions |

A resume-check thread waits at most 30 seconds; it does not scan the vault every 30 seconds or wake a sleeping Mac. Closing the browser leaves watching active while the server runs. The next start reconciles changes made while the server was stopped.

Unchanged reconciliation performs no content reads, embedding calls, or RDF revalidation. Metadata cannot detect a missed notification if identity, size, and modification time are all unchanged; Deep scan addresses suspected cases. Answer evidence is reread before use regardless.

Embedding cache keys include the actual input hash, model ID, dimensions, input rules, FastEmbed version, and SHA-256 of local model files. Changing models or dimensions rebuilds vectors; queries use only vectors ready for the new model. A provider silently changing a model under the same ID cannot be detected.

Vector failures preserve text search and retry with backoff from 30 seconds to 30 minutes. Recovering only a vector for unchanged text preserves section ID/revision. Nested SQLite transactions use SAVEPOINTs.

Changes from one note are coalesced to the newest version. Late work cannot overwrite a newer revision. Pending work is recovered on restart. Full RDF/SHACL regeneration, current-vault graph projection, exact vector-distance calculation, and a single SQLite connection remain implementation constraints.

History retention defaults to **Keep all**. Vault settings can opt into 30/90/365 days or manually delete older history. Automatic cleanup runs at startup and at most daily while running. Remove expired answer/source snapshots and related jobs/events, including recent jobs containing copied expired conversation context. Preserve recent saved answers, note indexes, relationships and downloaded models. Deleted job/run checks prevent late model replies from republishing removed history. Checkpoint/VACUUM reclaims SQLite space; failures surface a safe storage warning and support retry. Show database/WAL and downloaded-model usage separately. Backups and provider-held data are outside local cleanup.

App data includes duplicated passages, embeddings, conversations, jobs, reviews, and answer snapshots. Deleting local index and history removes that app data, including pending jobs and clarifications; it leaves original notes and downloaded public model files intact. It is not forensic secure erasure.

## 5. Retrieval and answer verification

Supported search modes are `lexical`, `semantic`, and `hybrid`. Apply ready-state, exclusion, domain, and recording-date filters consistently across all search paths.

When the user sets no date range, a relative recording period (last week, this week, this month, today, yesterday) is read from a Korean or English question. The compare, connections, count, and summarize intents and the investment domain are read the same way; the work domain uses the Korean word only, because English "work" also means "function". English words match from a word start, so "investigate" does not select the investment domain.

FTS retrieves up to 60 filtered candidates. Semantic retrieval also bounds candidates; rank fusion combines lexical, semantic, and relationship ranks rather than adding incompatible raw scores. Current weighted RRF uses lexical `1`, semantic `0.5`, and relationship `0.15`. Load passage bodies after ranking and deduplicate by common section ID. Relationship expansion uses controlled RDF index traversal.

For every answer:

1. Retrieve evidence from the current published revision.
2. Verify note identity, path, source lines, passage/content hashes, and revision.
3. Compare scoped conflict candidates and collect any required clarification.
4. Generate from verified evidence, or return source excerpts.
5. Recheck evidence, vault epoch, and cancellation before atomic publication.

Generated output uses `{"sentences":[{"text":"...","citations":["S123"]}]}`. Each sentence must cite current evidence IDs. Structure, length, and citation validation are enforced by the server. These checks do not establish semantic correctness; the original passages remain inspectable.

A rejected key, URL, or model ID (HTTP 401, 403, 404, or an invalid URL) switches to source excerpts until restart. A timeout, lost connection, HTTP 429, or 5xx response shows source excerpts for that answer and pauses generation calls for 60 seconds, so later questions do not wait on the provider again. An unreadable response, or valid JSON that fails answer/citation validation, falls back for that answer only.

Same-conversation follow-ups may use up to 20 completed turns from the same vault epoch as context. Explicit references to an earlier topic can augment retrieval terms. Prior generated answers are not factual evidence. Changing the vault configuration or exclusions prevents old conversation context from being sent on follow-ups.

Recent chats load up to 50 turns. Legacy single-question records remain readable, but records without a configuration epoch are not automatically used as follow-up context. Saved answers keep their original evidence snapshots and may differ from current files.

## 6. Question jobs and clarification

Jobs and ordered events are persisted in `query_jobs` and `query_events`. Unique request IDs support idempotent submission and clarification. Only one nonterminal question is allowed per conversation.

Actual stages are shown to users: finding evidence, verifying sources, comparing conflicts, awaiting clarification when needed, writing the answer, and rechecking sources. Events contain observed counts and timing rather than invented percentages or model reasoning.

Conflict comparison examines up to 12 retrieved passages plus up to 12 supplemental passages from the same notes under the same filters. Rules can flag differing explicit date fields with the same known recording date. A usable model can suggest other semantic differences. At most three validated issues are asked in sequence; this is not an exhaustive scan or a dedicated opposing-claim search.

Choices are `a`, `b`, `both`, `explain`, or `defer`. No source is preselected. Store clarification separately as `user_clarification`, scoped to `this_answer`. Do not alter notes or confirmed RDF relationships. Deferring keeps unresolved sources and returns a partial excerpt-based answer without generated prose.

A possible conflict is a temporary orange dashed graph overlay, not a confirmed ontology edge. Completed history retains the source pair, choice, explanation, and deferred state.

- Two workers; at most eight active or awaiting-user jobs.
- Keep each job's latest 64 events and terminal job records within the latest 100-job window. Final answer history is stored separately.
- Awaiting-user jobs survive reloads and restarts. Jobs actively running at restart become interrupted.
- Source or vault-epoch changes invalidate old confirmations instead of automatically reusing them.
- Cancellation prevents late publication but does not undo an API request already sent.
- Model and user waits release the common operation lock, allowing indexing and cancellation to continue.
- The UI polls conditionally every 750ms while running, and stops while hidden, awaiting a user, or terminal.
- While the model writes an answer, job responses include `draft`: the sentence texts read from the partial JSON so far. Drafts stay in memory only, never in job events or history. The UI labels them "Draft · not verified yet" and shows no citations. The checked answer replaces the draft; a fallback to source excerpts removes it.
- SSE supports header authentication, bounded replay, up to eight streams, and connections of up to 30 seconds.

Clarification reuse across questions and individual revocation are not implemented. Details: [answer progress and clarification](https://github.com/espseongsm/obsi-onto/blob/5897a1846c19d949fada7802115c3f7fd669123a/docs/answer-progress-and-clarification.md).

## 7. Suggested questions

Generate up to six questions after initial vault connection or a change to path, exclusions, or filename-date interpretation. Saving identical settings, changing refresh timing, reopening the app, and ordinary note edits do not regenerate them.

Use one verified passage from each of up to 24 ready notes, alternating work, investment, personal, and unclassified scopes and favoring recent recording dates within each scope. Each transmitted sample contains at most 120 characters each of title and heading, 600 characters of text, a recording date, and a source ID.

Validate output structure, lengths, cited IDs, and source subject names. Suggestions must reference actual sampled subjects. Set the scope from the cited passages' common classification, otherwise use all notes. This validates the sample contract, not whether retrieval can fully answer every suggestion.

External suggestion generation requires its own opt-in. Without a usable model, permission, or successful output, use actual note-title suggestions. With no valid source content, show an explanation. Store results, timestamps, and source locations in SQLite and reuse them until invalidated. Missing or interrupted suggestions are generated after startup reconciliation.

## 8. Interface and graph contracts

### Language and answer presentation

Use `lang="en"`, English controls/accessibility labels, and English date/time formatting. `uiText()` translates only known system messages and search-route labels at presentation time.

New generated answers, suggested questions, and clarification explanations default to English even with a question, evidence, or previous conversation in another language. Honor a different answer language only when the current question explicitly requests it. Preserve source quotes, extracted names, questions, notes, and existing saved content.

Use 16px answer text and generous line spacing, with supporting material below the answer. **Sources** and **Search & verification** are collapsed initially; **3D evidence graph** is open. Source tiles use two columns, switching to one at chat widths of 320px or less.

Source/citation selection opens the shared original-passage dialog with path, lines, recording date, saved revision, routes, and optional hash. It offers Obsidian and graph navigation, Escape/background dismissal, and focus restoration. Resolve citation IDs within their answer snapshot. Graph selection highlights the matching source without automatically opening the dialog or expanding a collapsed source list.

### Overview, snapshots, and camera

The chat overview projects indexed, ready notes and connected topics/tags within a 240-node, 480-link display budget. Return exact total/omitted node counts; link totals and omissions cover distinct folded connections among displayed nodes. Fold actual passage links/properties into note-level connections, preserving provenance counts. Excluded and pending notes are absent.

Independent detailed knowledge search and individual answer snapshots are limited to 80 nodes and 200 links. Default detailed search starts from up to 12 path-ordered notes and nearby two-hop connections; report shown and omitted counts. The combined chat overview/evidence map is capped at 240 nodes and 480 links, prioritizing answer evidence. Browser guards cap older saved payloads before classification, merging, layout and WebGL allocation. Search omitted records or explore a selected note through existing detailed search. These budgets do not bound the underlying RDF index.

Answer evidence retains its saved revision. Do not attach current connections to historical evidence when versions differ. Preserve existing node positions, camera, and selection while composing the map. Restoring a conversation starts at the whole-vault view.

A new question starts from the overview, visits at most three relevant locations, and ends by fitting all answer evidence. **Follow evidence**, **All evidence**, and **Stop tour** control the route. Direct camera manipulation cancels automatic movement. The route is visual exploration, not a model reasoning trace.

Graph controls support drag/arrow-key rotation, wheel or +/− zoom, right-button drag or two-finger pan, Home camera reset, Escape selection clearing, and rotation/label toggles. Focus the canvas for keyboard controls; the node selector offers an alternative to selecting a sphere.

### Knowledge areas, themes, and lifecycle

Ten display categories: AI & Models, Data & Analytics, Software & Infra, Work & Projects, Investing & Markets, Economy & Policy, Life & Health, Ideas & Learning, Journal, and Uncategorized.

`GraphCategories.decorate()` copies nodes and scores explicit tag/topic fields at 8, titles/names at 5, and folders at 2. Choose the highest score. Unmatched passages/reviewed records may inherit the source note's area; date-title or journal-folder notes fall back to Journal, otherwise Uncategorized. Expose the category reason. Do not scan source excerpts, invoke a model, alter snapshots, or create links.

Note, passage, topic, tag, reviewed claim, and reviewed activity remain the underlying node types. Selection keeps category colors and adds rings/emphasized connections. Final radii, including degree-based size adjustment, are multiplied by `0.85`.

Light uses cool whites and blue accents; Dark uses black and neutral gray with restrained blue; default AI uses deep blue, cobalt, and cyan. Shared tokens color the UI, graph, labels, legends, and badges. Restore the saved theme before initial paint; theme changes preserve camera, positions, and selection without model calls.

Desktop chat:graph defaults to 1:2. Persist divider ratios in browser storage; enforce minimum widths. Reset button, double-click, or Home restores 1:2; arrows resize, Shift makes larger steps, and Escape cancels a drag. At 1100px or less, stack the graph below chat while retaining the desktop ratio.

Use WebGL 2 for 3D with a node selector/source-inspector fallback. Automatic rotation is off by default and limited to about 30fps when enabled. Reduced-motion preferences skip flights and entrance/selection effects. Hidden/off-screen scenes stop rendering.

`GraphView.watch()` mounts open answer graphs near the viewport. When collapsed or far away, capture coordinates/camera/selection and free GPU resources. Restore them on return; dispose observers and handlers when replacing or deleting conversations.

## 9. Model configuration

The app loads the project `.env` without overriding same-named shell environment variables. Restart after changes. Keep keys in ignored `.env` or the process environment. Missing or invalid generation configuration must leave the app usable in search-only mode.

### Generation API

| Variable | Purpose |
|---|---|
| `OBSI_LLM_URL` | API base URL; the app appends `/chat/completions` |
| `OBSI_LLM_MODEL` | Model ID available at that endpoint |
| `OBSI_LLM_API_KEY` | Server-side API authentication key |
| `OBSI_ALLOW_EXTERNAL_GENERATION=1` | Permit external questions, retrieved/supplemental evidence, clarification, and bounded conversation context |
| `OBSI_ALLOW_EXTERNAL_SUGGESTIONS=1` | Separate permission to transmit sampled content for automatic suggestions; off by default |

The question screen and Vault settings show active external recipients and transmitted input scopes for embeddings, answers/relationship checks, and suggestions separately. Recipient metadata contains only scheme, hostname and optional port; never expose URL credentials, path/query values or API keys. Local processing is classified by the actual loopback hostname, independently of external permission flags.

The provider must support chat completions and JSON responses. Use HTTPS for external providers and include `/v1` when required. The bundled example model ID is not a promise of provider availability.

`.env.example` uses `OBSI_LLM_URL=${OPENAI_BASE_URL}` and `OBSI_LLM_API_KEY=${OPENAI_API_KEY}`. Either keep these references and fill `OPENAI_*`, or replace them with direct `OBSI_LLM_*` values. Shell-only `OPENAI_*` values are not automatically mapped if those references are removed. Edit existing entries rather than adding duplicates.

A compatible installed local model server at localhost, 127.0.0.1, or ::1 can work without a key or external-transmission opt-in; supply a key if that server requires it.

```sh
OBSI_LLM_URL=http://127.0.0.1:11434/v1 \
OBSI_LLM_MODEL=your-installed-model \
OBSI_LLM_API_KEY= \
target/release/obsi-onto
```

Generation requests use JSON response format and omit unsupported temperature overrides. Answer requests stream (`stream: true`, server-sent events) within the same response byte limit; a provider that ignores streaming and returns one JSON body is also accepted. Conflict, extraction, and suggestion requests do not stream. The configured status is not a live provider probe. Only HTTP 401, 403, 404, or an invalid URL disable generation until restart. Timeouts, lost connections, HTTP 429, and 5xx responses pause generation calls for 60 seconds. Unreadable JSON, or valid JSON that fails content/citation checks, falls back for the current answer. Local semantic search remains independent.

### Embeddings

Default: `sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2`, 384 dimensions, the fastembed ONNX export run with ONNX Runtime on the CPU. **Prepare local search model** downloads public model files; text and explicit relationships are usable beforehand.

| Variable | Purpose |
|---|---|
| `OBSI_EMBEDDING=external` | Select the external adapter |
| `OBSI_EMBED_URL` | HTTPS API base URL |
| `OBSI_EMBED_MODEL` | Embedding model ID; prefer a fixed version |
| `OBSI_EMBED_DIM` | Actual output vector dimensions |
| `OBSI_EMBED_API_KEY` | Server-side authentication key |
| `OBSI_ALLOW_EXTERNAL_EMBEDDING=1` | Separate opt-in for transmitting changed indexed passages and search questions |

Generation opt-in does not enable external embeddings or automatic external suggestions. Model/dimension changes rebuild vectors while text search stays available.

## 10. API and resource limits

Get a token from `GET /api/session` and send `X-Obsi-Token` on every other API, including GET. Never put tokens in URLs. Enforce local host/origin checks and reject external website requests. Serve a self-only content security policy; render user text without executing it.

| Endpoint | Contract |
|---|---|
| `GET /api/status` | Vault/indexing, model availability, sanitized recipients/data scopes, retention counts and storage usage |
| `POST /api/vault`, `POST /api/vault/pick-folder` | Configure the vault or select a macOS folder |
| `POST /api/query-jobs` | Submit question/filters and unique request ID; return 202 and persisted job state |
| `GET /api/query-jobs` | List active or awaiting-user jobs |
| `GET /api/query-jobs/{id}?after={seq}` | Return state or lightweight unchanged response |
| `GET /api/query-jobs/{id}/events` | Bounded SSE replay; support Last-Event-ID and token header |
| `POST /api/query-jobs/{id}/clarifications` | Submit question ID, version, unique request ID, choice, and explanation |
| `POST /api/query-jobs/{id}/cancel` | Cancel publication of the job |
| `POST /api/ask` | Compatibility runner; 200 on completion or 202 awaiting clarification |
| `GET /api/conversations`, `GET /api/conversations/{id}` | List or restore saved chats |
| `GET /api/graph?overview=true` | Ready-note overview with connected topics and tags |
| `GET /api/graph?q=...` | Bounded detailed graph search |
| `POST /api/history/retention` | Save keep-all (0) or 30/90/365 days; opting in immediately removes expired history |
| `POST /api/history/cleanup` | Delete records older than 30/90/365 days; return removed counts and reclaimed space |

Question requests use `question`, optional `conversation_id`, `domain`, `start`/`end` recording dates, `mode`, `generate`, and `request_id`. Strict models reject unknown fields, blank questions, invalid dates, or reversed date ranges. Request IDs are 16–80 characters using letters, digits, underscore, or hyphen. An `explain` choice requires nonblank explanation text.

| Resource | Limit |
|---|---|
| Question / clarification text | 3,000 / 2,000 characters |
| Mutation request body | 64KiB |
| Note / individual line | 8MiB / 16,384 characters |
| Frontmatter | 64KiB; depth 20; 4,000 nodes; YAML aliases unsupported |
| Generation request JSON | 256,000 bytes |
| Received model HTTP response | Generation 1,000,000 decoded bytes; embeddings 8,000,000 decoded bytes; reject excess while streaming, including bounded gzip/deflate decompression |
| Returned model content | 100,000 characters after HTTP-body validation |
| Overview / combined browser graph | 240 nodes / 480 links; tour input at most 240 IDs |
| Generated answer | At most 40 sentences; each at most 5,000 characters with 1–24 citations |
| Generation concurrency | Two slots; 60-second request timeout |

Reject special files and symlink traversal. Open sources relative to the vault directory descriptor and verify file identity before/after reading. New data directories use owner-only `0700`; database and lock files use `0600`.

## 11. Running and data locations

| Item | Default |
|---|---|
| Browser address | `http://127.0.0.1:8765`; override with `--port` |
| App data | `~/Library/Application Support/obsi-onto/`; override with `OBSI_DATA_DIR` |
| SQLite/history | `index.sqlite3` and related files in the app data directory |
| File settling delay | 2 seconds; adjustable in Vault settings |
| Idle reconciliation | 30 minutes; adjustable in Vault settings |

The server opens the default browser once ready. File access to `web/index.html` shows launch instructions rather than a working application. No login item is installed.

Keep app data outside the vault and cloud-synced folders. Known iCloud/File Provider paths and paths inside the vault are rejected; other cloud-managed folders still require user judgment. A custom data directory does not automatically move existing data. Only one process may use a data directory. Temporary directories are unsuitable for retained data.

Only one vault is connected at a time. Changing folders requires deleting the previous local index/history. Schema upgrades add job tables and vector-retry columns automatically; stop the old process before starting an updated version.

## 12. Development and validation

```sh
cargo fmt --check
cargo build --release --locked
cargo test --locked
npm ci --ignore-scripts
npm run test:graph
npx playwright install --only-shell chromium
npm run test:browser   # needs the release build
```

Check syntax for changed browser/build JavaScript with `node --check path/to/file.js`. Rebuild the locally bundled renderer only when necessary:

```sh
npm ci --ignore-scripts --no-audit --no-fund
npm run build:graph
```

`.github/workflows/security.yml` runs regression/browser tests, locked Rust (`cargo audit`) and JavaScript vulnerability audits, and Gitleaks secret detection on pull requests, main pushes, manual runs and weekly. PR/push secret checks scan the event's commit range; weekly/manual checks scan the full reachable history. Actions are pinned to verified commits, Gitleaks is fixed at 8.30.1, checkout credentials are not persisted, and permissions are read-only. Secret findings do not create PR comments or upload reports. Browser fixtures use only a temporary fictional vault, no `.env`, and no model API requests.

Rerun retrieval evaluation with `OBSI_TEST_DATA_DIR=<app data folder> cargo test --release evaluation -- --ignored` after preparing the local embedding model in that folder. It does not load `.env`. It uses five fictional notes and 20 Korean questions in a temporary database, uses local embeddings and no generation, and writes `docs/evaluation.json`.

The latest implementation checks passed **121 Rust tests**, **28 JavaScript tests**, and **4 Chromium browser tests**, plus rustfmt and diff whitespace checks. The two tests that need the real model (the comparison with Python fastembed vectors and the retrieval evaluation) passed when run on request. `cargo audit` found no vulnerabilities in 237 locked crates; it warns that `chrono` and `paste` (used by `tokenizers`) are unmaintained. npm audit reported zero known vulnerabilities. Tests use fictional vaults and model doubles, including real macOS file notifications. Restricted environments can block watcher notifications. GitHub-hosted checks are additional to this local verification; see the pull request checks for their latest status.

| Existing development measurement | Result and scope |
|---|---|
| Retrieval on five fictional notes / 20 questions | Hit@5 was 20/20 for lexical, lexical+vector, and lexical+vector+relationship paths; lexical ranking was best on this tuned development sample. The Rust rerun gave the same rank for all 60 question/path pairs |
| Unchanged five-note reconciliation | Zero content reads, embedding calls, and RDF revalidations; approximately 0.9ms elapsed in one cached run |
| Refactor benchmark on 1,000 synthetic notes | Hybrid search median 131.3→39.9ms; answer without LLM 165.2→79.2ms, using fake embeddings and three-run medians (Python version) |
| Server process on 1,000 synthetic notes, Python → Rust | Without the model: peak memory 145.2→78.1 MB, total CPU 8.07→3.44 s. With the model: total CPU 44.9→35.5 s, peak memory 832.3→1,094.0 MB on macOS (see §14) |

These are development measurements, not held-out proof of real-vault quality or performance. Live answer semantics, conflict precision/recall, broad retrieval quality, large-vault resource use, iCloud latency, and sleep/resume behavior need further evaluation.

Acceptance checks cover original-file preservation, exclusions, source versions/citations, all-path filters, update/move/delete recovery, unchanged-input reuse, search-only fallback, cancellation, stale confirmation rejection, durable conversations, graph coordination, and bounded rendering.

Details: [retrieval evaluation](https://github.com/espseongsm/obsi-onto/blob/5897a1846c19d949fada7802115c3f7fd669123a/docs/evaluation.md), [refactor implementation](https://github.com/espseongsm/obsi-onto/blob/5897a1846c19d949fada7802115c3f7fd669123a/docs/refactor-implementation.md), and [benchmark conditions](https://github.com/espseongsm/obsi-onto/blob/5897a1846c19d949fada7802115c3f7fd669123a/docs/refactoring-review.md). Supporting documents and the historical development log retain their original language.

## 13. Preview and documentation

The preview implementation is on `main`. [PR #1](https://github.com/espseongsm/obsi-onto/pull/1) merged the initial MVP into `main`; [PR #2](https://github.com/espseongsm/obsi-onto/pull/2) merged the preview into `feat/initial-mvp` after PR #1 had landed, so it did not reach `main` until [PR #4](https://github.com/espseongsm/obsi-onto/pull/4) merged `codex/initial-preview` into `main`. The README installation command clones the default branch.

Public materials include application code, ontology schemas, fictional examples, tests, technical documents, and a GIF/MP4/poster. The recording uses 80 fictional English notes and source search without an LLM; captions and the closing card were added during editing. It does not demonstrate generated-answer quality.

Exclude `.env`, keys, personal vaults, databases, session files, and personal screenshots from publication. LinkedIn drafts are files only; they have not been posted.

- [README: English quick start and daily use](README.md)
- [Architecture and processing diagrams](https://github.com/espseongsm/obsi-onto/blob/5897a1846c19d949fada7802115c3f7fd669123a/docs/architecture.md)
- [Question scenarios](https://github.com/espseongsm/obsi-onto/blob/5897a1846c19d949fada7802115c3f7fd669123a/docs/question-scenarios.md)
- [Media and LinkedIn drafts](https://github.com/espseongsm/obsi-onto/blob/5897a1846c19d949fada7802115c3f7fd669123a/docs/media/README.md)
- [Development history](daily-development-report.md)

Keep user-facing instructions and concise features in README. Keep configuration details, API/storage contracts, implementation limits, and validation in this specification. Record dated changes in the development log rather than duplicating chronology in the PRD.

## 14. Rust migration (done)

The backend moved from Python to Rust in eight steps. The browser interface, the `/api/*` contracts, the environment variables and the SQLite schema did not change, so an app data folder from the Python version works without changes. On the first start, only the semantic vectors are rebuilt (step 7). Step 8 removed the Python code. Comments that name a Python reference (`app/*.py`, `tests/test_*.py`) refer to the last Python version, commit `a81c99b`.

| Step | Scope | Status |
|---|---|---|
| 1 | Cargo project, settings, SQLite store (`rusqlite`, FTS5, `sqlite-vec` 0.1.6) | Done |
| 2 | Markdown and frontmatter parsing, file reads, link resolution, indexing | Done |
| 3 | RDF projection, structural validation, graph neighbors | Done |
| 4 | Retrieval, rank fusion, source verification | Done |
| 5 | HTTP server, local security boundary, static files | Done |
| 6 | Question jobs, SSE, model calls, suggestions, retention | Done |
| 7 | File watching and local embeddings | Done |
| 8 | Benchmark comparison and removal of the Python code | Done |

Both implementations opened the same database file. Until step 8, `scripts/parity.py` checked index parity in CI: it indexed `examples/vault` and `tests/parity-vault` (hard cases) with both implementations and compared notes, passages, search tokens and links. It then added reviewed and unreviewed candidates to the Python database; both implementations projected its RDF graph, and the triples, the check result and the graph neighbors of every active passage had to be equal. Both then answered the same questions in each search mode on that database: the plan, the verified evidence rows in order, the graph paths and the warnings had to be equal. The script, its `obsi-onto <vault>`, `--graph` and `--retrieve` commands and `tests/parity-vault` were removed with the Python code.

Known differences from Python in step 2: files are indexed in sorted path order, so passage IDs can differ; week dates such as `2026-W01-1` are not read as recording dates; a Markdown link with an invalid IPv6 address is kept as a link and does not put the note in the error state; error texts for unreadable files and failed model calls differ. YAML follows the YAML 1.1 value rules of PyYAML, but the parser accepts YAML 1.2 syntax.

Step 3 has no SHACL engine. `src/ontology/shapes.rs` checks the four shapes of `ontology/shapes.ttl` directly (counts, classes, datatypes, minimum values); a test keeps its targets and paths equal to that file, so a change to `shapes.ttl` must also change `shapes.rs`. Known differences from Python in step 3: when a check fails, the report text differs from pySHACL; the first line, `Relationship provenance validation failed: `, is the same. The graph views (`/api/graph`, the answer graph) move with the HTTP server in step 5.

Step 4 keeps the Python store's locking: the SQLite connection sits behind a reentrant lock, and a nested transaction is a savepoint. The semantic search route is checked with deterministic test vectors; the comparison with the real model comes with the local embeddings in step 7.

Steps 5 and 6 add the server: `obsi-onto [--port N]` serves the browser interface and every `/api/*` route on `127.0.0.1` (`tiny_http`, 32 worker threads). It keeps the FastAPI boundary: the origin and `Sec-Fetch-Site` checks, the session token, the 64 KiB body limit, the trusted host names and the security headers on every reply. Question jobs run on two worker threads and keep the Python job tables, events, conflict questions and restart rules. Model calls use `ureq` with `rustls`; gzip and deflate bodies are decoded with byte limits. Suggested questions, history retention and relationship candidates move with them. The browser tests now start the release build through `tests/browser_server.cjs`.

A script that started both servers on the same vault compared status, asks in each mode, graphs, conversations, jobs, error replies, retention and deletion. On `examples/vault` and `tests/parity-vault` it found 0 differences.

Known differences from Python in steps 5 and 6:

- There is no `/docs`, `/redoc` or `/openapi.json`.
- A 422 reply lists `type`, `loc` and `msg` for each failed field; it does not send `input` or `ctx`.
- A model reply must start within 60 seconds, as in Python, but the whole body can take up to 300 seconds.
- The progress stream (`/api/query-jobs/{id}/events`) closes the connection after each stream; the interface polls and does not use it.
- Every reply closes its connection (`Connection: close`). The task pool of `tiny_http` 0.12 loses a wake-up when several connections arrive together, and a connection can then wait for a thread until another kept-alive connection closes. The first page load after a start opens several connections at once and sometimes waited more than 30 seconds (the browser test failed in CI on PR #11 and PR #13). With 12 parallel kept-alive connections to a new server, 2 to 4 waited in 2 of 3 runs before the change; after it, none of 240 connections waited. A server test checks the header with 16 parallel connections.

Step 7 adds file watching and local embeddings:

- File events come from `notify` 8 (FSEvents on macOS, inotify on Linux) and use the same debounced queue as Python. A rescan flag (FSEvents `MustScanSubDirs`, `UserDropped`, `KernelDropped`, or an inotify overflow) marks every note for checking and requests a deep scan. A notification error shows "File watching stopped. File metadata will be checked again.", checks all metadata and starts a new watch.
- The local model is the fastembed export `Qdrant/paraphrase-multilingual-MiniLM-L12-v2-onnx-Q`, pinned to revision `faf4aa42` with the size and SHA-256 digest of each file. It runs with ONNX Runtime 1.31 (`ort` 2.0.0-rc.15, linked into the binary) and `tokenizers` 0.22, with fastembed's settings: truncation at 128 tokens, batch-longest padding, batches of 16, 2 threads, all graph optimizations, and mean pooling in `f64` without normalization.
- "Prepare model" keeps correct cached files and downloads only missing or changed ones from Hugging Face over HTTPS. The download uses the system trust store, so it works on a network that inspects TLS with a company certificate. The cache layout is the same as fastembed's, in `models/` of the app data folder.
- The fingerprint in `models/ready.json` ends with the runtime, `ort2.0.0-rc.15`. On the first start after Python, the vector key changes, so the stored vectors are rebuilt from the cached weights without a download. A test keeps this runtime name equal to the `ort` version in `Cargo.toml`.
- An external embedding endpoint (`OBSI_EMBEDDING=external`) uses the same bounded HTTP reader as generation and the `OBSI_EMBED_API_KEY` bearer key.

Check the local model against Python fastembed with `OBSI_TEST_DATA_DIR=<app data folder> OBSI_TEST_VECTORS=<json> cargo test --release matches_python -- --ignored`, where the JSON holds texts and their Python vectors. On 29 texts (Korean, English, emoji, empty text and texts longer than 128 tokens), the lowest cosine similarity was 0.9999999999999997, with cached files and after a new download.

Semantic search over HTTP, with the real model in both servers: semantic answers were identical. On the same database, all hybrid answers, their routes and graph paths were also identical. When each server builds its own index, 3 of 18 hybrid answers listed two passages in a different order. The graph route sorts neighbors by section IRI, and section IDs and note IDs differ between two separately built indexes (see step 2).

The release binary is about 38 MB because ONNX Runtime is linked into it.

Step 8 compares the two servers and removes the Python code. `docs/benchmarks/process_baseline.py` (Python standard library only) starts a server process, indexes synthetic notes over HTTP and measures memory, CPU time and response times. Medians of five fresh processes on the same Mac (macOS 27, arm64, 14 cores), 1,000 notes, no LLM; see `docs/benchmarks/python-process-baseline*.json` and `docs/benchmarks/rust-process*.json`:

| Measure | Python, no model | Rust, no model | Python, model | Rust, model |
|---|---:|---:|---:|---:|
| Startup | 476 ms | 30 ms | 519 ms | 37 ms |
| Memory when idle | 76.5 MB | 12.4 MB | 76.5 MB | 12.4 MB |
| Indexing, wall time | 2.03 s | 0.75 s | 16.78 s | 16.57 s |
| Indexing, CPU time | 1.66 s | 0.47 s | 33.51 s | 30.02 s |
| Ask, lexical | 53.8 ms | 32.7 ms | 60.0 ms | 34.6 ms |
| Ask, hybrid | 54.5 ms | 33.0 ms | 95.4 ms | 49.1 ms |
| Ask, semantic | – | – | 95.0 ms | 55.7 ms |
| Graph overview | 12.8 ms | 2.2 ms | 11.7 ms | 2.2 ms |
| Graph search | 74.1 ms | 34.4 ms | 72.1 ms | 33.9 ms |
| Memory after indexing | 132.6 MB | 52.9 MB | 815.8 MB | 1,088.8 MB |
| Peak memory | 145.2 MB | 78.1 MB | 832.3 MB | 1,094.0 MB |
| Total CPU time | 8.07 s | 3.44 s | 44.9 s | 35.5 s |

With the model, indexing time is set by the model and is the same. Memory is higher in Rust on macOS. With one indexed note, the live allocations are about the same (514 MB in Rust, 537 MB in Python, from `vmmap`); the tokenizer of the 250,000-word vocabulary uses about 280 MB of this. The difference is freed large blocks that the macOS allocator keeps after ONNX Runtime loads the model: `Malloc Large (empty)` is 365 MB in Rust and 35 MB in Python. `malloc_zone_pressure_relief` returns 0 bytes for them. Turning off memory patterns, the CPU arena or prepacking, or putting initializers in the device allocator, did not change them. The undocumented `MallocLargeCache=0` setting makes the allocator return these blocks. Linux was not measured.

Since 2026-12-06, on macOS, the server sets `MallocLargeCache=0` when embeddings are local: `serve` runs the program again once with the setting (same PID), because libmalloc reads it only at process start. A value that is already set is kept, so `MallocLargeCache=1` turns this off. External embeddings and other systems do not change. Medians of five runs of each build, old and new in turn, 1,000 notes; see `docs/benchmarks/malloc-cache-ab.json`. Microsoft Defender used about one CPU core during all runs, so these times are higher than in the table above:

| Measure | Model, before | Model, after | No model prepared, before | No model prepared, after |
|---|---:|---:|---:|---:|
| Startup | 33 ms | 62 ms | 34 ms | 62 ms |
| Indexing, wall time | 17.56 s | 17.54 s | 0.98 s | 2.25 s |
| Indexing, CPU time | 30.66 s | 29.94 s | 0.53 s | 1.20 s |
| Ask, hybrid | 61.7 ms | 63.6 ms | 39.8 ms | 44.0 ms |
| Memory after indexing | 1,083.9 MB | 734.0 MB | 53.8 MB | 52.0 MB |
| Peak memory | 1,109.0 MB | 831.0 MB | 78.1 MB | 75.3 MB |
| Total CPU time | 36.33 s | 35.79 s | 3.80 s | 4.43 s |

With the model, memory is 32% lower after indexing and 25% lower at the peak, and CPU time is the same. The second start adds about 28 ms. Before the model is prepared, the setting has no memory benefit and indexing needs about twice the CPU time, because each freed large block goes back to the system. This state lasts only until the model is prepared.

The retrieval evaluation is now an ignored Rust test (§12). On the same notes and questions, its metrics and all 60 question ranks were equal to the Python result; hybrid search took 3.2 ms per question instead of 32 ms.

Step 8 removed `app/`, `main.py`, the Python tests, `scripts/parity.py`, `scripts/evaluate.py`, `docs/benchmarks/refactor_baseline.py`, `pyproject.toml` and `uv.lock`. CI now builds and tests the Rust code, runs the JavaScript and browser tests, and audits the Rust and JavaScript dependencies.
