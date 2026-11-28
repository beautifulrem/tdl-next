# Filtering (`expr`) & Filename Templates (`text/template`)

`tdl-next` provides a clean-room evaluator compatible with Go [`expr-lang/expr`](https://github.com/expr-lang/expr) for filtering and dynamic routing, alongside a Go `text/template` + `tplfunc` engine for output filenames.

---

## 1. Discovering Available Fields with `-`

Pass `-` to `--filter` (`-f`), `--to`, `--edit`, or `--caption` to print every field and type available in that command's environment on `stdout`:

```sh
tdl chat ls -f -
tdl chat export -f -
tdl dl -u https://t.me/telegram/1 --filter -
tdl up --to -
tdl fwd --from https://t.me/telegram/1 --to -
```

---

## 2. Filter Expressions (`--filter` / `-f`)

### Chat List Filtering (`tdl chat ls -f <EXPR>`)

Environment (`ChatDialog`): `ID`, `Type` (`"private"`, `"group"`, `"channel"`), `VisibleName`, `Username`, `Topics`.

```sh
# Channels whose title contains "Rust" or "Tech"
tdl chat ls -f 'Type == "channel" && (VisibleName contains "Rust" || VisibleName contains "Tech")'

# Supergroups with forum topics
tdl chat ls -f 'len(Topics) > 0'
```

### Message Filtering (`tdl dl --filter` & `tdl chat export -f`)

Environment (`EnvMessage`): `ID`, `Date` (Unix seconds), `Message` (text/caption), `Views`, `Forwards`, `Pinned`, `Silent`, `Mentioned`, `FromID`, `Media` (`Name`, `Mime`, `Size`, `Width`, `Height`, `Duration`).

```sh
# Videos between 10 MiB and 2 GiB posted after 2025-01-01
tdl dl -f export.json \
  --filter 'Media != nil && Media.Mime startsWith "video/" && Media.Size >= 10485760 && Media.Size <= 2147483648 && Date >= 1735689600'

# Messages containing PDF attachments or specific keywords
tdl chat export -c @research -T last -i 1000 \
  -f '(Media != nil && Media.Name endsWith ".pdf") || (Message contains "paper")' \
  -o papers.json
```

---

## 3. Dynamic Routing & Caption Expressions (`--to`, `--caption`, `--edit`)

### Upload Routing & Captions (`tdl up`)

Environment (`UploadEnv`): `FilePath`, `FileName` *(filename stem without extension, matching Go `tdl` parity)*, `FileExt`, `MIME`, `ThumbPath`.

```sh
# Route videos to @video_archive and everything else to Saved Messages ("me")
tdl up -p ./mixed_dir --to 'MIME startsWith "video/" ? "@video_archive" : "me"'

# Route into a specific forum topic by returning a { Peer, Thread } map
tdl up -p ./docs --to '{ Peer: "-1001234567890", Thread: 42 }'

# Generate HTML-formatted captions dynamically
tdl up -p ./releases -c me --caption '"<b>" + FileName + FileExt + "</b> (<code>" + MIME + "</code>)"'
```

### Forward Routing & Caption Editing (`tdl fwd`)

Environment (`ForwardEnv`): `From` (`ID`, `Username`, `Name`), `Message` (full `EnvMessage`).

```sh
# Rewrite captions while cloning messages (HTML tags <b>, <i>, <code>, <pre>, <a href="...">, <tg-spoiler> supported)
tdl fwd --from export.json --to me --mode clone \
  --edit 'Message.Message + "\n\n<i>Source: " + From.Name + " (#" + string(Message.ID) + ")</i>"'
```

---

## 4. Output Filename Templates (`--template`)

Default template:

```text
{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}
```

### Template Variables

| Variable | Description |
|---|---|
| `.DialogID` | Chat/channel numeric ID |
| `.MessageID` | Message ID within the dialog |
| `.MessageDate` | Message Unix timestamp (seconds) |
| `.FileName` | Original media filename (or generated fallback) |
| `.FileSize` | Formatted human-readable file size (e.g. `12.4 MiB`) |
| `.FileSizeBytes` | Exact byte count (`u64`) |
| `.MimeType` | MIME type string (e.g. `video/mp4`) |
| `.MessageText` | Message caption / body text |
| `.DownloadDate` | Current Unix timestamp when queued |

### Built-In Template Functions

| Function | Example | Output / Behavior |
|---|---|---|
| `filenamify` | `{{ filenamify .FileName }}` | Strips unsafe path/OS chars, reserved DOS names, and control bytes |
| `formatDate` | `{{ formatDate .MessageDate "2006-01-02" }}` | Formats Unix timestamp using Go reference time (`2006-01-02 15:04:05`) |
| `replace` | `{{ replace .FileName " " "_" }}` | Replaces substrings |
| `lower` / `upper` | `{{ lower .FileName }}` | Case conversion |
| `snakecase` / `kebabcase` / `camelcase` | `{{ snakecase .FileName }}` | Identifier casing helpers |
| `trim` / `substr` | `{{ substr 0 40 .MessageText }}` | Whitespace trimming and character slicing |

### Example Naming Recipes

```sh
# Organize into per-dialog, per-month subdirectories (contained safely inside -d ./downloads)
tdl dl -f export.json -d ./downloads \
  --template '{{ .DialogID }}/{{ formatDate .MessageDate "2006-01" }}/{{ .MessageID }}_{{ filenamify .FileName }}'
```

> **Path Safety**: Every rendered template path is validated by `SafePath::resolve_contained` so untrusted `.FileName` or `.MessageText` values from Telegram can never escape `-d <DIR>` via `..`, absolute paths, or symlinks.
