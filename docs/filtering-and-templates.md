# Filtering and templates

**English** · [简体中文](zh/filtering-and-templates.md)

How to pick the files you want, name them, and format captions.

- [Filter downloads](#filter-downloads)
- [Filter uploads](#filter-uploads)
- [Filter an exported list with jq](#filter-an-exported-list-with-jq)
- [File name templates](#file-name-templates)
- [Captions and Telegram HTML](#captions-and-telegram-html)

## Filter downloads

| Option | Keeps |
|---|---|
| `-i`, `--include <EXT>` | Files with one of these extensions. |
| `-e`, `--exclude <EXT>` | Files without any of these extensions. Cannot be combined with `--include`. |
| `--mime <MIME>` | Files whose MIME type starts with one of these values, such as `video/` or `image/png`. |
| `--min-size <BYTES>` | Files of at least this size. |
| `--max-size <BYTES>` | Files of at most this size. |

A file must pass every filter you give. Separate several values with commas. Sizes are in bytes: 1 MiB is `1048576`, and 1 GiB is `1073741824`.

```sh
# MP4 and MKV videos between 10 MiB and 2 GiB
tdln dl -f tdln-export.json --include mp4,mkv --min-size 10485760 --max-size 2147483648

# Everything except images
tdln dl -f tdln-export.json --exclude jpg,jpeg,png,webp
```

Add `--dry-run` to see which files remain without downloading them.

## Filter uploads

`tdln up` filters by extension. This is useful for folders with mixed content:

```sh
tdln up -p ./holiday --include jpg,jpeg,png --photo --group
```

## Filter an exported list with jq

For other conditions, edit the list before you download it. `tdln chat export` writes plain JSON, and `dl -f` accepts the edited file.

```sh
# Only messages whose text mentions "invoice"
tdln chat export -c @example --with-content -o all.json
jq '.messages |= map(select((.text // "") | test("invoice"; "i")))' all.json > invoices.json
tdln dl -f invoices.json
```

## File name templates

`--template` (or `TDLN_TEMPLATE`) sets the name of each downloaded file, relative to the download folder. A `/` creates a subfolder. The default is:

```text
{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}
```

One folder per chat:

```sh
tdln dl -f tdln-export.json \
  --template '{{ filenamify .DialogTitle }}/{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}'
```

One folder per month:

```sh
tdln dl -f tdln-export.json \
  --template '{{ formatDate .MessageDate "%Y-%m" }}/{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}'
```

### Fields

| Field | Value |
|---|---|
| `.DialogID` | ID of the chat. |
| `.DialogTitle` | Name of the chat. If it is renamed, new files get the new name. |
| `.MessageID` | ID of the message. |
| `.MessageDate` | Date of the message, in Unix seconds. |
| `.FileName` | Original file name, or a generated one if the file has none. |
| `.FileCaption` | Caption or text of the message. |
| `.FileSize` | Readable size, such as `12.50 MB`. |
| `.DownloadDate` | Time the download was queued, in Unix seconds. |

### Functions

| Function | Result |
|---|---|
| `filenamify` | A safe file name: no reserved characters, control characters, or reserved Windows names, and at most 100 characters. |
| `lower` | Lowercase. |
| `upper` | Uppercase. |
| `formatDate` | A date in your time zone. Write the format after the field, in quotes, with [`strftime` codes](https://docs.rs/jiff/latest/jiff/fmt/strtime/index.html#conversion-specifications) such as `%Y-%m-%d`. The default is `%Y%m%d%H%M%S`. Only for `.MessageDate` and `.DownloadDate`. |

`{{-` and `-}}` remove the spaces next to them.

When `filenamify` shortens a long name, it keeps the extension.

> [!IMPORTANT]
> Always use `filenamify` with `.DialogTitle`, `.FileName` and `.FileCaption`. Other people choose their content.

Each pair of braces holds one field, with at most one function in front: `{{ .MessageID }}` or `{{ lower .FileName }}`. Pipes, nested functions, and conditions do not work and exit with code `2`.

### Names that are rejected

A file name can never leave the download folder. Names with `..`, absolute paths, and paths through symbolic links are refused with exit code `5`.

If two files of one run need the same name, or one needs a folder where the other needs a file, the first one keeps the name and the other fails. `--dry-run` shows such conflicts. Keep `.DialogID` and `.MessageID` in your template to avoid them.

## Captions and Telegram HTML

`tdln up --caption` and `tdln fwd --edit` take text in Telegram HTML:

```sh
tdln up -p ./build.zip -c @example --caption '<b>Build 42</b> — <code>v1.2.0</code>'
```

| Format | Tags |
|---|---|
| Bold | `<b>`, `<strong>` |
| Italic | `<i>`, `<em>` |
| Underline | `<u>`, `<ins>` |
| Strikethrough | `<s>`, `<strike>`, `<del>` |
| Spoiler | `<tg-spoiler>`, `<span class="tg-spoiler">` |
| Code | `<code>`, `<pre>`, `<pre><code class="language-rust">` |
| Link | `<a href="https://example.com">`, `<a href="tg://user?id=123">` |
| Quote | `<blockquote>`, `<blockquote expandable>` |
| Line break | `<br>` |

Write `&amp;`, `&lt;`, and `&gt;` for the characters `&`, `<`, and `>`. Invalid HTML exits with code `2`.

When you forward an album in `clone` mode, each item keeps its own caption. `--edit` replaces all of them with one caption on the first item, and `--drop-captions` removes them.
