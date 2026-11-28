# Filtering and templates

Several `tdl` options take a small program instead of a fixed value: expressions select messages, route uploads and forwards, and build captions, and templates name downloaded files. This page describes both languages and the data each option can use. Both use the same syntax and field names as Go tdl.

- [Expressions](#expressions)
- [Listing the available fields](#listing-the-available-fields)
- [Filtering chats](#filtering-chats)
- [Filtering messages](#filtering-messages)
- [Routing and captions for uploads](#routing-and-captions-for-uploads)
- [Routing and captions for forwards](#routing-and-captions-for-forwards)
- [Filename templates](#filename-templates)

## Expressions

Expressions use the [expr](https://expr-lang.org/) language. These options accept one:

| Option | Result |
|---|---|
| `tdl chat ls -f` | `true` to keep a chat. |
| `tdl chat export -f`, `tdl dl --filter` | `true` to keep a message. |
| `tdl up --to`, `tdl fwd --to` | A chat, or a `{ Peer, Thread }` map. |
| `tdl up --caption`, `tdl fwd --edit` | A string of Telegram HTML. |

The parts you will use most:

| Syntax | Example |
|---|---|
| Comparison | `Views > 1000`, `Type == "channel"` |
| Logic | `&&`, `\|\|`, `!` (or `and`, `or`, `not`) |
| String tests | `Name contains "x"`, `startsWith`, `endsWith`, `matches "regex"` |
| Membership | `Type in ["group", "channel"]` |
| Conditional | `cond ? "a" : "b"` |
| String concatenation | `"#" + string(ID)` |
| Functions | `len`, `lower`, `upper`, `trim`, `replace`, `split`, `string`, `int`, `now`, and the rest of the expr built-ins |

Quote expressions in single quotes in the shell so that `"` and `$` reach `tdl` unchanged.

For `--to`, `--caption` and `--edit`, you can also pass the path of a file that contains the expression.

## Listing the available fields

Pass `-` instead of an expression to print the fields that option can use, with their types:

```sh
tdl chat ls -f -
tdl chat export -f -
tdl dl --filter -
tdl up --to -
tdl fwd --to -
```

```text
$ tdl up --to -
FilePath: string # File path
FileName: string # File name
FileExt: string # File extension
ThumbPath: string # Thumbnail path
MIME: string # File mime type
```

## Filtering chats

`tdl chat ls -f` evaluates each chat with these fields:

| Field | Type | Description |
|---|---|---|
| `ID` | int | Chat ID. |
| `Type` | string | `private`, `group` or `channel`. |
| `VisibleName` | string | Chat title, or the user's name. |
| `Username` | string | Public username. |
| `Topics` | list | Forum topics, each with `ID` and `Title`. |

```sh
# Channels whose title mentions Rust or Tech
tdl chat ls -f 'Type == "channel" && (VisibleName contains "Rust" || VisibleName contains "Tech")'

# Groups with forum topics
tdl chat ls -f 'len(Topics) > 0'
```

## Filtering messages

`tdl dl --filter` and `tdl chat export -f` evaluate each message with these fields:

| Field | Type | Description |
|---|---|---|
| `ID` | int | Message ID. |
| `Date` | int | Send time, Unix seconds. |
| `Message` | string | Message text or caption. |
| `FromID` | int | Sender ID. |
| `Views` | int | View count. |
| `Forwards` | int | Forward count. |
| `Pinned` | bool | Whether the message is pinned. |
| `Silent` | bool | Whether it was sent without a notification. |
| `Mentioned` | bool | Whether it mentions you. |
| `FromScheduled` | bool | Whether it was a scheduled message. |
| `Media.Name` | string | File name. Empty if there is no media. |
| `Media.Size` | int | File size in bytes. `0` if there is no media. |
| `Media.DC` | int | Data center that stores the file. |

```sh
# Files of at least 10 MiB posted since 2025-01-01
tdl dl -f export.json --filter 'Media.Size >= 10485760 && Date >= 1735689600'

# PDF files, or messages that mention "paper"
tdl chat export -c @research -T last -i 1000 \
  -f 'lower(Media.Name) endsWith ".pdf" || Message contains "paper"' \
  -o papers.json
```

The MIME type is not available to expressions. To filter by type, combine `--filter` with `tdl dl`'s own options, which are applied first:

```sh
# Videos between 10 MiB and 2 GiB posted since 2025-01-01
tdl dl -f export.json --mime video/ \
  --min-size 10485760 --max-size 2147483648 \
  --filter 'Date >= 1735689600'
```

## Routing and captions for uploads

`tdl up --to` and `tdl up --caption` evaluate each file with these fields:

| Field | Type | Description |
|---|---|---|
| `FilePath` | string | Path of the file. |
| `FileName` | string | File name without its extension. |
| `FileExt` | string | Extension, including the dot (for example `.mp4`). |
| `MIME` | string | Detected MIME type. |
| `ThumbPath` | string | Path of the thumbnail, if any. |

`--to` returns either a chat (`"me"`, `"@username"`, a numeric ID or a link) or a map with `Peer` and `Thread` to send into a forum topic. A plain chat name such as `--to @archive` also works.

```sh
# Videos to @video_archive, everything else to Saved Messages
tdl up -p ./mixed --to 'MIME startsWith "video/" ? "@video_archive" : "me"'

# Into topic 42 of a forum group
tdl up -p ./docs --to '{ Peer: "-1001234567890", Thread: 42 }'

# Caption with the file name in bold and the MIME type as code
tdl up -p ./releases -c me --caption '"<b>" + FileName + FileExt + "</b> (<code>" + MIME + "</code>)"'
```

## Routing and captions for forwards

`tdl fwd --edit` is evaluated for each message. `tdl fwd --to` is evaluated once per batch of messages sent together (for example an album), using the first message. Both see these fields:

| Field | Type | Description |
|---|---|---|
| `From.ID` | int | Source chat ID. |
| `From.Username` | string | Source chat username. |
| `From.VisibleName` | string | Source chat title. |
| `Message` | object | The message, with the same fields as in [Filtering messages](#filtering-messages), for example `Message.ID` or `Message.Media.Size`. |

`--to` works as for uploads. `--edit` replaces each caption, and makes `tdl` copy the messages instead of forwarding them.

```sh
# Large files to one channel, the rest to another
tdl fwd --from export.json --to 'Message.Media.Size > 104857600 ? "@big_files" : "@archive"'

# Copy messages and add a source line to each caption
tdl fwd --from export.json --to me \
  --edit 'Message.Message + "\n\n<i>Source: " + From.VisibleName + " (#" + string(Message.ID) + ")</i>"'
```

### Caption HTML

`--caption` and `--edit` results are parsed as Telegram HTML. Supported tags:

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

Standard HTML entities such as `&amp;` and `&lt;` are decoded. Because the result is HTML, a literal `<` or `&` in the original text (for example in `Message.Message`) is read as markup.

## Filename templates

`tdl dl` names each file with a template written in Go's [`text/template`](https://pkg.go.dev/text/template) syntax. Set it with the global `--template` option or `TDL_TEMPLATE`. The default is:

```text
{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}
```

### Variables

| Variable | Description |
|---|---|
| `.DialogID` | Chat ID. |
| `.MessageID` | Message ID. |
| `.MessageDate` | Send time, Unix seconds. |
| `.FileName` | Original file name, or a generated one if the media has none. |
| `.FileCaption` | Message text or caption. |
| `.FileSize` | Human-readable size, for example `12.40 MB`. |
| `.DownloadDate` | Time of the download, Unix seconds. |

### Functions

| Function | Example | Result |
|---|---|---|
| `filenamify` | `{{ filenamify .FileName }}` | Removes characters and names that are unsafe in file names. An optional second argument sets a maximum length. |
| `formatDate` | `{{ formatDate .MessageDate "2006-01-02" }}` | Formats a Unix time in the local time zone, using Go's layout notation. Without a layout, uses `20060102150405`. |
| `replace` | `{{ replace .FileName " " "_" }}` | Replaces text. Takes one or more old/new pairs. |
| `lower`, `upper` | `{{ lower .FileName }}` | Changes case. |
| `snakecase`, `kebabcase`, `camelcase` | `{{ kebabcase .FileCaption }}` | Converts to an identifier style. Dots are treated as word separators. |
| `repeat` | `{{ repeat "-" 3 }}` | Repeats a string. |
| `now` | `{{ now }}` | Current Unix time. |
| `rand` | `{{ rand 0 1000 }}` | Random integer from the first argument up to (not including) the second. |

The standard `text/template` functions are also available, including `printf`, `slice`, `len`, `index`, `eq`, `ne`, `lt`, `gt`, `and`, `or` and `not`, as well as `if`, `else` and `with` blocks.

### Examples

```sh
# One directory per chat and month
tdl dl -f export.json -d ./downloads \
  --template '{{ .DialogID }}/{{ formatDate .MessageDate "2006-01" }}/{{ .MessageID }}_{{ filenamify .FileName }}'

# Zero-padded message ID and the first 40 characters of the caption
tdl dl -f export.json \
  --template '{{ printf "%06d" .MessageID }}_{{ filenamify .FileCaption 40 }}_{{ filenamify .FileName }}'
```

A `/` in the result creates subdirectories under the `-d` directory.

### Path safety

Every rendered path must stay inside the `-d` directory. A path that would escape it, through `..`, an absolute path or a symbolic link, is rejected, so file names and captions from Telegram cannot write files elsewhere on disk. A rejected path fails with [exit code 5](cli.md#exit-codes).

## See also

- [CLI reference](cli.md)
- [Quickstart](quickstart.md)
- [Compatibility with Go tdl](compatibility.md)
