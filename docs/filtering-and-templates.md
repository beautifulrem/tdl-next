# Filtering and templates

`tdl-next` uses explicit CLI flags for media filtering and forum topic routing, literal Telegram HTML for captions, and a safe placeholder template formatter (`TemplateRenderer` in `crates/tdl-core/src/template.rs`) for downloaded filenames.

> **Note:** The legacy Go `expr` interpreter (`--filter`, `-` schema introspection, expression `--to`/`--edit`/`--caption`) and Go `text/template` VM control blocks and functions (`if`/`range`, pipes, `formatDate`, `replace`, `snakecase`, `kebabcase`, `camelcase`, `repeat`, `trim`, `substr`) are not included in `tdl-next`.

- [Download and upload filters](#download-and-upload-filters)
- [Destination peers, forum topics and HTML captions](#destination-peers-forum-topics-and-html-captions)
- [Filename templates](#filename-templates)

## Download and upload filters

### Download filters (`tdl dl`)

`tdl dl` filters media by extension, MIME type prefix and byte size:

| Option | Description |
|---|---|
| `-i`, `--include <EXT>` | Only download these comma-separated extensions. Conflicts with `--exclude`. |
| `-e`, `--exclude <EXT>` | Skip these comma-separated extensions. Conflicts with `--include`. |
| `--mime <MIME>` | Only download these comma-separated MIME prefixes (for example `image/` or `video/mp4`). |
| `--min-size <BYTES>` | Inclusive minimum media size in bytes. |
| `--max-size <BYTES>` | Inclusive maximum media size in bytes. |

```sh
# Download MP4/MKV videos between 10 MiB and 2 GiB from an exported chat JSON
tdl dl -f export.json -d ./downloads \
  --include mp4,mkv \
  --mime video/ \
  --min-size 10485760 \
  --max-size 2147483648

# Skip temporary or tiny files
tdl dl -f export.json -d ./downloads --exclude tmp,part --min-size 1024
```

### Upload filters (`tdl up`)

`tdl up` supports `-i`/`--include` and `-e`/`--exclude` (mutually exclusive) when walking directories:

```sh
# Upload only JPEG and PNG images as grouped photo albums
tdl up -p ./mixed_dir -c me --include jpg,jpeg,png --photo --group
```

For custom metadata queries over chats or exported histories, pipe `tdl chat ls --json` or exported JSON through `jq` before passing filtered exports or links to `tdl dl`.

## Destination peers, forum topics and HTML captions

`tdl up` and `tdl fwd` accept literal peer identifiers (`me`/`self`, `@username`, numeric ID or Telegram URL), optional forum `--topic` IDs, and literal Telegram HTML strings:

- **`tdl up`**: `-c`/`--chat <PEER>` (defaults to Saved Messages), `--topic <ID>` (requires `--chat`), `--caption <TEXT>`
- **`tdl fwd`**: `--to <PEER>` (defaults to Saved Messages), `--topic <ID>`, `--edit <TEXT>` (implies `--mode clone`)

```sh
# Upload into a forum topic with an HTML caption
tdl up -p ./releases -c -1001234567890 --topic 42 \
  --caption '<b>Release Artifact</b> — <code>v1.0.0</code>'

# Clone messages into a forum topic with an overridden HTML caption
tdl fwd --from export.json --to @archive_channel --topic 7 --mode clone \
  --edit '<b>Archived</b> — <i>mirrored by tdl-next</i>'
```

### Supported HTML tags

`--caption` and `--edit` strings are parsed as Telegram HTML:

| Tags | Formatting |
|---|---|
| `<b>`, `<strong>` | Bold |
| `<i>`, `<em>` | Italic |
| `<u>`, `<ins>` | Underline |
| `<s>`, `<strike>`, `<del>` | Strikethrough |
| `<code>` | Inline code |
| `<pre>`, `<pre><code class="language-rust">` | Code block, optionally with a language |
| `<a href="...">` | Link, including `tg://user?id=<id>` mentions |
| `<blockquote>`, `<blockquote expandable>` | Quote |
| `<tg-spoiler>`, `<span class="tg-spoiler">` | Spoiler |
| `<br>` | Line break |

Standard HTML entities such as `&amp;` and `&lt;` are decoded.

## Filename templates

`tdl dl` names each file using the global `--template` option or `TDL_TEMPLATE`. The default is:

```text
{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}
```

### Placeholders

| Placeholder | Description |
|---|---|
| `.DialogID` | Chat or channel numeric ID. |
| `.MessageID` | Message ID within the dialog. |
| `.MessageDate` | Message send time, Unix seconds. |
| `.FileName` | Original media file name, or a generated fallback if the media has none. |
| `.FileCaption` | Message text or caption (when present). |
| `.FileSize` | Binary-formatted file size (`B`, `KB`, `MB`, `GB`, `TB`). |
| `.DownloadDate` | Time the download was queued, Unix seconds. |

### Helpers and whitespace trimming

| Helper / Syntax | Example | Behavior |
|---|---|---|
| `filenamify` | `{{ filenamify .FileName }}` | Strips illegal path/OS characters, reserved Windows device names, NUL/control bytes, and Unicode bidi controls. |
| `lower` | `{{ lower .FileName }}` | Converts the field to lowercase. |
| `upper` | `{{ upper .FileName }}` | Converts the field to uppercase. |
| `{{- ... -}}` | `{{- .FileName -}}` | Trims adjacent spaces, tabs and newlines on the marked side(s). |

> **Single-level helpers:** Helpers (`filenamify`, `lower`, `upper`) take a single field argument (`{{ helper .Field }}`) and cannot be nested (for example `{{ lower (filenamify .FileName) }}` fails with exit code `2`) or chained with pipes (`|`). Always use `filenamify` for untrusted `.FileName` or `.FileCaption` values; only use `lower` or `upper` directly when filenames are already known to be path-safe.

### Examples

```sh
# One subdirectory per dialog with sanitized filenames
tdl dl -f export.json -d ./downloads \
  --template '{{ .DialogID }}/{{ .MessageID }}_{{ filenamify .FileName }}'

# Lowercase trusted filenames inside per-dialog subdirectories
tdl dl -f export.json -d ./downloads \
  --template '{{ .DialogID }}/{{ .MessageID }}_{{ lower .FileName }}'

# Include message timestamp and formatted binary size
tdl dl -f export.json -d ./downloads \
  --template '{{ .DialogID }}_{{ .MessageDate }}_{{ .FileSize }}_{{ filenamify .FileName }}'
```

A `/` in the template creates subdirectories under the `-d` directory.

### Path safety

Every rendered path is validated by `SafePath::resolve_contained` so untrusted `.FileName` or `.FileCaption` values from Telegram cannot escape `-d <DIR>` through `..`, absolute paths, symlinks, or Unicode bidirectional spoofing characters. A rejected path fails with [exit code 5](cli.md#exit-codes).

## See also

- [CLI reference](cli.md)
- [Quickstart](quickstart.md)
- [Compatibility with Go tdl](compatibility.md)
