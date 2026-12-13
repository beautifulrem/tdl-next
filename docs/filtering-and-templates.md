# Filtering and templates

**English** · [简体中文](zh/filtering-and-templates.md)

`tdln` uses explicit CLI flags for media filtering and forum topic routing, literal Telegram HTML for captions, and a non-Turing-complete placeholder formatter (`TemplateRenderer`) for output filenames.

- [Download and upload filters](#download-and-upload-filters)
- [Forum topics and HTML captions](#forum-topics-and-html-captions)
- [Filename templates](#filename-templates)

## Download and upload filters

### Download filters (`tdln dl`)

| Option | Description |
|---|---|
| `-i`, `--include <EXT>` | Download only these comma-separated extensions (conflicts with `--exclude`). |
| `-e`, `--exclude <EXT>` | Skip these comma-separated extensions (conflicts with `--include`). |
| `--mime <MIME>` | Download only media matching these comma-separated MIME prefixes (for example `image/`, `video/mp4`). |
| `--min-size <BYTES>` | Inclusive minimum media size in bytes. |
| `--max-size <BYTES>` | Inclusive maximum media size in bytes. |

```sh
# Keep MP4/MKV videos between 10 MiB and 2 GiB
tdln dl -f tdln-export.json -d ./downloads \
  --include mp4,mkv \
  --mime video/ \
  --min-size 10485760 \
  --max-size 2147483648

# Exclude temporary suffixes and tiny attachments
tdln dl -f tdln-export.json -d ./downloads --exclude tmp,part --min-size 1024
```

### Upload filters (`tdln up`)

When walking directories, `tdln up` supports mutually exclusive `-i` / `--include` and `-e` / `--exclude` extension filters:

```sh
tdln up -p ./mixed_dir -c me --include jpg,jpeg,png --photo --group
```

> [!TIP]
> For custom metadata queries across exported messages, filter `tdln-export.json` with `jq` before passing the filtered file to `tdln dl -f`.

## Forum topics and HTML captions

For uploads and forwards, `--topic 1` selects General and sends an ordinary group post. Uploads to General share a delivery receipt with uploads that omit `--topic`. Larger IDs select the corresponding forum topic. See the [Telegram forum rules](https://core.telegram.org/api/forum).

`tdln up` and `tdln fwd` accept literal peer identifiers (`me`/`self`, `@username`, numeric ID, or link), optional forum `--topic <ID>`, and Telegram HTML strings:

- **`tdln up`**: `-c` / `--chat <PEER>` (default Saved Messages), `--topic <ID>` (requires `--chat`), `--caption <HTML>`
- **`tdln fwd`** accepts `--to <PEER>` (default Saved Messages), `--topic <ID>` and `--edit <HTML>`. A nonblank edit selects `clone` mode. If the parsed text is empty or whitespace, including an empty tag such as `<b></b>`, the original text and selected mode stay in effect.

When cloning an album, each item keeps its own caption and formatting, including when `--desc` reverses the order. Use `--drop-captions` to remove all original captions or a nonblank `--edit` to replace them with one caption on the first item of each batch.

```sh
tdln up -p ./releases -c -1001234567890 --topic 42 \
  --caption '<b>Release Artifact</b> — <code>v0.1.0</code>'

tdln fwd --from tdln-export.json --to @archive_channel --topic 7 --mode clone \
  --edit '<b>Archived</b> — <i>mirrored by tdln</i>'
```

Supported Telegram HTML tags: `<b>`/`<strong>`, `<i>`/`<em>`, `<u>`/`<ins>`, `<s>`/`<strike>`/`<del>`, `<code>`, `<pre>` (`<code class="language-...">`), `<a href="...">` (including `tg://user?id=<id>`), `<blockquote>` / `<blockquote expandable>`, `<tg-spoiler>` / `<span class="tg-spoiler">`, `<br>`, and standard HTML entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`).

## Filename templates

`tdln dl` formats each relative destination path with `--template` (or `TDLN_TEMPLATE`). Default:

```text
{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}
```

If two paths in a batch require the same name to be both a file and a directory, such as `report` and `report/clip.bin`, the first item in plan order keeps its path. Both `--dry-run` and execution report the later conflict, even with `--overwrite`.

### Placeholders

| Placeholder | Value |
|---|---|
| `.DialogID` | Numeric dialog or channel ID. |
| `.MessageID` | Message ID within the dialog. |
| `.MessageDate` | Message timestamp in Unix seconds. |
| `.FileName` | Original media filename (or deterministic fallback when unnamed). |
| `.FileCaption` | Message caption or text body. |
| `.FileSize` | Binary-formatted size (`B`, `KB`, `MB`, `GB`, `TB`). |
| `.DownloadDate` | Unix timestamp when the transfer was queued. |

### Single-level helpers & whitespace trimming

| Syntax | Example | Behavior |
|---|---|---|
| `filenamify` | `{{ filenamify .FileName }}` | Strips Unicode bidi controls, replaces reserved OS/path/control chars, guards Windows device names (`CON`, `NUL`, etc.), and caps segment length (`<= 255` UTF-8 bytes). |
| `lower` | `{{ lower .FileName }}` | Lowercases the resolved field value. |
| `upper` | `{{ upper .FileName }}` | Uppercases the resolved field value. |
| `{{- ... -}}` | `{{- .DialogID -}}` | Trims adjacent whitespace on the marked side(s). |

> [!IMPORTANT]
> Each action accepts either a bare field (`{{ .Field }}`) or **one** helper plus one field (`{{ helper .Field }}`). Parenthesized sub-expressions, chained helpers, and pipes (`|`) are rejected with exit code `2`. Always use `filenamify` on untrusted `.FileName` and `.FileCaption` values.

```sh
# Group downloads into per-dialog subdirectories with sanitized names
tdln dl -f tdln-export.json -d ./downloads \
  --template '{{ .DialogID }}/{{ .MessageID }}_{{ filenamify .FileName }}'

# Include message Unix timestamp and binary file size
tdln dl -f tdln-export.json -d ./downloads \
  --template '{{ .DialogID }}_{{ .MessageDate }}_{{ .FileSize }}_{{ filenamify .FileName }}'
```

### Path containment

Every rendered template path is verified by `SafePath::resolve_contained` so untrusted Telegram filenames cannot escape `-d <DIR>` via `..`, absolute paths, Windows drive/UNC prefixes, symlinks, or Unicode bidi spoofing (rejected paths exit with code [`5`](cli.md#exit-codes)).
