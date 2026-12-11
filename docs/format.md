# The `.postino` file format

This document describes the `.postino` request file format and the `.env` environment file
format as actually implemented in `crates/postino-format`. It is the reference for anyone
writing or editing these files by hand, or building another tool that reads or writes them.

A `.postino` file is one HTTP request: method, URL, headers, query parameters, an optional
authorization, a body, an optional pre-request script, an optional post-response script, and free-form docs. A collection
is just a folder of `.postino` files, so folders and files are what you see in git.

## 1. Example

This is the full example used as a fixture in `crates/postino-format/src/format.rs` (it round
trips exactly, byte for byte):

```
POST {{baseUrl}}/users
Content-Type: application/json
Authorization: Bearer {{token}}
X-Timestamp: {{ now() }}
# X-Debug: 1

::: query
page = 1
# verbose = true

::: body json
{ "name": "{{userName}}", "id": "{{requestId}}" }

::: pre
vars.set("requestId", util.uuid());

::: post
test("created", () => {
  expect(res.status).toBe(201);
});
env.set("userId", res.json().id);
```

## 2. General rules

- Encoding is UTF-8.
- Line endings: both `\n` and `\r\n` are accepted when reading. The serializer always writes
  `\n`, and normalizes any input to `\n` internally before parsing, so a file saved by Postino
  never has `\r\n` in it even if it started with some.
- The request **name** shown in the sidebar is the file name without the `.postino` extension.
  Sidebar order is a natural sort of names (so `item2` sorts before `item10`), folders first.

## 3. Request line

The first non-blank line of the file is the request line: `<METHOD> <URL>`.

- `METHOD` is the first whitespace-separated token. It becomes one of the standard `Method`
  variants (`GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `HEAD`, `OPTIONS`) when it matches one of
  those words exactly, or `Method::Custom(token)` otherwise, keeping the token verbatim. This
  means any token works as a custom method as long as it parses (see the validation rule below),
  including one made only of digits or symbols; it does not have to look like a real HTTP verb.
- The parser rejects a method token that contains any lowercase ASCII letter, with
  `invalid method`. It does **not** require every character to be an uppercase letter: digits and
  symbols are fine as long as there is no lowercase letter. `get https://...` is rejected;
  `PURGE https://...` and `M3THOD https://...` are accepted.
- The rest of the line, trimmed, is the URL. It may contain `{{ }}` markers and can already
  include a literal query string; if there is also a `::: query` section, its entries are
  appended (see §7.5).
- A missing URL (`GET` alone on the line) is a parse error, `missing URL in request line`.
- A file that is empty or contains only blank lines has no request line at all: `missing request
  line`, reported at line 1.

## 4. Header block

Every line right after the request line is a header, until the first blank line or the first
section marker (`::: `), whichever comes first.

- An active header line is `Name: value`, split on the **first** `:` only, both sides trimmed.
  So a value that itself contains a colon (a URL, a time) is kept intact:
  `Location: https://a.test/b:8080` parses to `Location` / `https://a.test/b:8080`.
- A line whose first non-space character is `#` is a **disabled** header: the `#` and any spaces
  after it are stripped, then the rest is parsed as `Name: value` as usual, with `enabled: false`.
- A header line with no `:` at all is a parse error, `invalid header line`.
- Header order is preserved exactly as written, including the mix of enabled and disabled
  entries.
- A header line is subject to the same `::: ` escaping described in §7.4, in case a header value
  were ever to start with the section marker text (practically never happens, since the line
  starts with `Name:`, but the serializer applies the same escaping function uniformly).

If the header block ends because of a blank line, that blank line is consumed. If it ends because
a `::: ` marker was found directly (no blank line in between), the marker line is left for the
section parser to read next.

## 5. Sections

After the header block, the rest of the file is zero or more **sections**, each introduced by a
line starting with `::: ` (three colons and a space): `::: <kind> [argument]`.

- **Kind matching is case-sensitive.** `::: Query` or `::: PRE` are `unknown section kind`
  errors, not `query`/`pre` in disguise.
- Blank lines between the header block and the first section, and between sections, are skipped
  by the parser; any number of blank lines is fine. A non-blank line that is not a section marker
  where a section is expected is a parse error, `expected a section marker`, whether that happens
  right after the header block or between two sections.
- Each section kind may appear **at most once**. A second `::: query`, or a second `::: body`
  even with a different type argument, is `duplicated section`.
- An unrecognized kind is `unknown section kind`. The only recognized kinds are `query`, `path`,
  `auth`, `body`, `pre`, `post` and `docs`.
- `query`, `path`, `pre`, `post` and `docs` take no argument; giving one (`::: pre extra`) is
  `section "pre" does not take an argument`.
- `body` requires exactly one argument, its type: `json`, `text`, `xml`, `form` or `multipart`. No argument at
  all is `missing body type`; any other word is `unknown body type`.
- `auth` requires exactly one argument, its type: `inherit`, `none`, `basic`, `bearer`, `apikey` or `oauth2`. No argument at
  all is `missing auth type`; any other word is `unknown auth type`. `inherit` and `none` take no field lines.
- The content of a section is every line after its marker, up to the next `::: ` marker or end of
  file. **Trailing blank lines of that content are dropped** (interior blank lines are kept, so a
  multi-paragraph `docs` section can have blank lines between paragraphs; only the ones right
  before the next marker or EOF are trimmed).

### 5.1 `query` and `path`

Lines are `key = value`, split on the first `=`, both sides trimmed. A `#` prefix (with optional
following spaces) disables the entry, same convention as headers. A line without `=` is a key
with an empty value (`verbose` alone becomes the key `verbose` with value `""`). Blank lines
inside the section are ignored and produce no entry.

`path` holds the values for `:name` path variables in the URL path; when enabled and non-empty,
each entry replaces matching `:name` segments when the request is resolved.

### 5.2 `auth <type>`

How the request authenticates. Each non-blank line is `field = value`, split on the first `=`,
both sides trimmed, so a value can contain `=` but cannot start or end with spaces. A line whose
first non-space character is `#` is a comment and is ignored (there is no disabled field). Every
value may hold `{{ }}` markers and template functions.

| Type | Fields |
|---|---|
| `inherit` | none (inherits from the enclosing `.collection.postino` chain; default for newly created requests) |
| `none` | none (explicitly disables inherited authorization) |
| `basic` | `username`, `password` |
| `bearer` | `token` |
| `apikey` | `name` (the header or query parameter name), `value`, `in` (`header` or `query`) |
| `oauth2` | `profile` (the name of an `[oauth.<name>]` table of `.postino/project.toml`), `scope` (asks for another scope than the profile's) |

- A field the type does not have is `unknown field "<field>" for auth "<type>"`; the same field
  twice is `duplicated auth field`; a line without `=` is `invalid auth line`; an `in` other than
  `header` or `query` is `invalid API key location`. Each error points at the offending line.
- A field that is not written is empty, and `in` defaults to `header`.
- The serializer writes the fields in the order of the table, leaves out the empty ones and
  always writes `in`. A typed auth with every field empty is still written as a bare heading
  (`::: auth bearer`), like an empty body (§5.3), since its type would otherwise be lost.

```
GET {{baseUrl}}/me

::: auth apikey
name = X-API-Key
value = {{apiKey}}
in = header
```

What is sent, applied by the runner after the pre script and while variables are replaced (§9),
so a pre script's `vars.set()` reaches it:

- `basic`: `Authorization: Basic <base64 of username:password>`, encoded after the markers are
  replaced. Nothing is sent when both fields are empty.
- `bearer`: `Authorization: Bearer <token>`. Nothing is sent when the token is empty.
- `apikey`: a header, or a query parameter appended after the `::: query` entries and
  percent-encoded like them. Nothing is sent when the name is empty.
- An enabled header of the same name (ignoring case), or for `in = query` an enabled `::: query`
  entry of the same name (case sensitive), wins: the auth adds nothing. Names are compared after
  their markers are replaced.
- `oauth2`: the token of the profile for the active environment, obtained or renewed before the
  pre script (see `docs/oauth.md`), as `Authorization: <prefix> <token>` (`Bearer` by default)
  or as a query parameter, following the same rule of an enabled header or entry winning.
  Nothing is sent when the token cannot be obtained.
- The pre script's `req` does not include what the auth adds; the post script's `req`, which is
  the request as sent, does.

### 5.3 `body <type>`

- `json`, `text`, `xml`: the section content is kept as raw text, joined back with `\n`.
- `form`: the content uses the same `key = value` lines as `query` (including the `#` disable
  prefix and the no-`=` rule).
- `multipart`: the same lines as `form`, sent as `multipart/form-data`. A value `@path` sends that
  file (a relative path starts at the workspace folder) and `@@text` is the text `@text`. The
  model is `Body::Multipart(Vec<KeyValue>)`, read with `postino_core::multipart_value`. The runner
  encodes it, with a boundary derived from the contents, and reads the files on every send; a
  file it cannot read stops the send with `HttpError::InvalidRequest`.
- Unlike the other sections, `body` is still written to the file even when its text is empty:
  `Body::Json(String::new())` serializes as a `::: body json` heading with no content lines
  underneath, because the body's *type* is information that would otherwise be lost. This is the
  one section whose presence does not depend on whether it has any content, only on whether the
  request has a body at all (`Body::None` is what is actually omitted).

### 5.4 `pre` / `post`

Raw JavaScript text, run as described in `docs/scripting.md`.

### 5.5 `docs`

Free-form Markdown notes, raw text, not interpreted by Postino itself.

## 6. Canonical serialization order

The serializer always writes, in this exact order: request line, headers, then (only if there is
at least one non-empty section) a blank line followed by the sections `path`, `query`, `auth`,
`body`, `pre`, `post`, `docs` in that fixed order, each pair of sections separated by exactly one
blank line. The file always ends with a single trailing `\n`.

An important detail: **the blank line that separates the header block from the sections is only
written when there is at least one section to write.** A request with no query, no body, no
scripts and no docs (just method, URL and headers) serializes as the request line and headers
with no trailing blank line at all, for example:

```
GET https://example.com
Accept: */*
```

A section that is structurally absent is omitted entirely: an empty `query` list, `Auth::None` in a `.postino` request file,
`Body::None`, or an empty `pre_script`/`post_script`/`docs` string. (`Auth::Inherit` in a request file is written as `::: auth inherit`.) See §5.2 and §5.3 for the two
exceptions (an `auth` or a `body` whose type is set but whose content is empty).

The parser accepts sections in any order and with any spacing; only the serializer is canonical.
This is what keeps git diffs clean: two semantically identical requests always serialize to the
exact same bytes.

## 7. Escaping

### 7.1 Why

A raw section's content (a script, a JSON body, a docs paragraph) is plain text that could,
coincidentally, contain a line that looks like a section marker (`::: something`). Since the
parser scans for the next `::: ` line to know where a section ends, that line would otherwise be
misread as the start of a new section.

### 7.2 The rule

Exactly one escaping rule covers this, applied uniformly wherever a line could be confused with a
marker (raw section content, and header lines, see §4):

- **On write:** if a line, after stripping any number of leading backslashes, starts with
  `::: `, one backslash is prepended to it.
- **On read:** if a line, after stripping any number of leading backslashes, starts with `::: `,
  exactly one leading backslash is removed from it (if the line has no leading backslash at all,
  it is left as is, since it does not need unescaping).

This means:

| Original content line | Written as | Read back as |
|---|---|---|
| `::: not a section` | `\::: not a section` | `::: not a section` |
| `\::: already had a backslash` | `\\::: already had a backslash` | `\::: already had a backslash` |
| `regular text` | `regular text` | `regular text` |

So a single backslash is always added on write and always removed on read, regardless of how many
backslashes were already there; a genuinely literal backslash right before `::: ` in the source
data survives by picking up one more backslash each round trip, which is exactly what makes
`serialize(parse(text)) == text` and `parse(serialize(model)) == model` both hold.

### 7.3 Round-trip guarantee

`serialize(parse(text)) == text` for every canonically formatted file, and
`parse(serialize(model)) == model` for every model built in Rust. Both directions are covered by
tests in `crates/postino-format/src/format.rs` and the fixtures under
`crates/postino-format/tests/fixtures/`, including CRLF input, escaped markers, empty values,
unicode, `=` inside values, and `:` inside header values.

## 8. Collection settings (`.collection.postino`)

A subfolder in the workspace can contain a `.collection.postino` file holding shared settings for
every request beneath it (and nested subfolders). The workspace root itself is not a collection and
cannot have a `.collection.postino` file.

- **Structure:** no request line. Starts with an optional top header block (same `Name: value` and
  `#` disable syntax as §4), followed by zero or more sections from `vars`, `auth`, `pre`, `post`
  (in canonical order when serialized).
- **`::: vars`:** `key = value` lines (same line rules as `::: query`, including `#` to disable).
  Inner collection variables override outer collection variables; both sit between session variables
  and the active environment (§9).
- **`::: auth <type>`:** same syntax as §5.2. An omitted `::: auth` section defaults to `inherit`
  (and `Auth::Inherit` is omitted when serializing), whereas `Auth::None` is written as
  `::: auth none` so an explicit opt-out of parent collection auth round-trips.
- **`::: pre` / `::: post`:** shared pre-request and post-response JavaScript, run from outermost
  collection to innermost collection before the request's own script.
- **Empty file removal:** when all headers, variables, scripts are empty and `auth` is `inherit`,
  `CollectionSettings::is_empty()` is true and saving removes `.collection.postino` from disk
  instead of leaving an empty file.

## 9. Environment files (`.env`)

`environments/<name>.env`, one flat list of variables, versioned normally.
`environments/<name>.local.env` is the optional, gitignored counterpart for secrets; its values
override `<name>.env`. Add this to the workspace's `.gitignore`:

```
*.local.env
```

The `environments/` folder itself is not shown as a collection in the sidebar; it is read
separately.

Rules, exactly as implemented in `crates/postino-format/src/env.rs`:

- One `KEY=value` per line, split on the **first** `=`.
- The **key** is trimmed. The **value is kept verbatim**, with no trimming, no quoting and no
  escaping: `KEY = value with spaces ` parses to key `KEY`, value `" value with spaces "` (the
  leading/trailing spaces around the value are part of it).
- A line is a comment, and is skipped, when its **trimmed** content starts with `#` (so an
  indented `  # comment` still counts as a comment). Comment detection happens on the trimmed
  line; the actual key/value split, when the line is not a comment, still uses the untrimmed line.
- Blank lines (empty or whitespace-only) are skipped.
- A non-blank, non-comment line with no `=` at all is a parse error: `missing '=' in ...`.
- Both `\n` and `\r\n` are accepted on read; the serializer always writes `\n`.
- Duplicate keys are **not** merged: every line becomes its own entry, in file order. When looking
  a variable up (see §9), the **first** matching entry in a layer wins, so if a key is defined
  twice in the same file, its first definition is the one that is actually used; the later
  duplicate is parsed but never seen.

Merging `<name>.local.env` over `<name>.env` (done by `postino-workspace`, not this module): a key
present in both keeps its **position** from the base file but takes its **value** from the local
file; a key only in the local file is appended at the end, in the local file's order. At least one
of the two files must exist for `load_environment` to succeed.

### 9.1 Workspace configuration (`.postino/project.toml`)

Settings that belong to the workspace and are shared through git, parsed by
`crates/postino-format/src/project.rs` and read and written by `postino-workspace`'s
`load_project` and `update_project`. A TOML file:

```toml
version = 1

[environments]
order = ["local", "dev", "staging", "prod"]

[environments.colors]
local = "teal"
```

- The file is **optional**. A workspace without it behaves as if it were empty, and opening a
  workspace never creates it. It is written when Postino creates a workspace, and the first time
  the user changes something it holds; following a rename or a delete of an environment only
  updates a file that exists.
- `version` is the format version, `1`.
- `[environments]` holds `order`, the environment names in the order the user chose (#216),
  and `[environments.colors]`, a color name per environment (#217): `red`, `orange`, `amber`,
  `green`, `teal`, `blue`, `violet`, `pink` or `grey`. An environment without a color, or with a
  name Postino does not know, uses the automatic color of its name.
- Keys Postino does not know are kept when it saves the file. Values of the wrong type are
  ignored. A file that is not valid TOML is reported and never overwritten.
- Keys are written sorted, so the same configuration always gives the same text.

## 10. Variable resolution

`{{name}}` (whitespace inside the braces is allowed: `{{ name }}`) is replaced wherever
interpolation runs: the URL, header names and values, query keys and values, the fields of the
`auth` section, form field keys and values, and raw bodies (`json`/`text`/`xml`). Lookup order, **first hit wins**:

1. request variables set by the pre script this run (`vars.set`);
2. runtime environment overrides set by scripts (`env.set`), kept for the whole app session;
3. collection variables from enclosing `.collection.postino` files (innermost subfolder wins over outer subfolders);
4. the active environment (`.local.env` merged over `.env`, see §9).

A disabled entry (`enabled: false`) in any layer is skipped as if it were not present, falling
through to the next layer.

An unresolved `{{name}}` (no matching variable in any layer) is left exactly as written in the
output, and reported as a warning (`unknown variable`) alongside the run's result; it never aborts
anything.

The value of a variable from a collection (layer 3) or the active environment (layer 4) is interpolated in turn (#301), with
the same four-layer lookup: `usersUrl = {{baseUrl}}/v2/users` sends the URL with `baseUrl`
replaced, and template functions inside the value are evaluated. A value that leads back to a
variable already being expanded (`a = {{b}}`, `b = {{a}}`) is not expanded: the marker stays as
written and a `circular variable reference: a -> b -> a` warning is reported. Values set by
scripts (layers 1 and 2) and the results of template functions are copied as is and never
rescanned (`{{outer}}` where a script set `outer` to `{{inner}}` stays `{{inner}}`). An unmatched
`{{` with no following `}}` anywhere in the rest of the text is left untouched with no warning at
all: it is simply not treated as a marker.

## 11. Template functions

Inside `{{ }}`, content that looks like `name(arg, arg, ...)` (an identifier immediately followed
by `(`, ending in `)`) is evaluated as a function call instead of looked up as a variable name.

**Grammar:** `name(arg, arg, ...)`, comma-separated, no nesting of calls and no operators. Each
argument is one of:

- a double-quoted string literal, with `\"` and `\\` as the only recognized escapes
  (`"user:pass"`, `"say \"hi\""`);
- a bare integer literal (`1`, `-5`);
- a bare identifier, looked up as a variable using the exact same three-layer lookup as §9.

**Built-in functions:**

| Function | Arguments | Result |
|---|---|---|
| `uuid()` | none | a random UUID v4 |
| `now()` | none | milliseconds since the Unix epoch |
| `isoDate()` | none | current UTC time, RFC 3339 (`2026-09-25T13:11:00Z`) |
| `randomInt(min, max)` | two integers | a random integer in `[min, max]` inclusive (bounds swapped if `min > max`) |
| `randomString(len)` | one integer | a random alphanumeric string of that length (at most 1,048,576 characters, longer fails) |
| `base64Encode(str)` | one string | standard base64 encoding |
| `base64Decode(str)` | one string | the decoded string (errors if not valid base64 or not valid UTF-8 once decoded) |
| `urlEncode(str)` | one string | percent-encoded, unreserved characters `A-Z a-z 0-9 - . _ ~` left as is |

**Error behavior:** an unknown function name, the wrong number of arguments, an argument of the
wrong type (for example a string where an integer is expected), or an unresolved variable used as
an argument, all behave exactly like an unresolved plain variable (§9): the whole `{{ ... }}`
marker is left untouched in the output, and one warning is added. Nothing here ever aborts
interpolation.

Each occurrence is evaluated independently: `{{ uuid() }}|{{ uuid() }}` produces two different
UUIDs.

These functions are implemented once, in plain Rust, in `postino-core::functions`, and reused
verbatim by `postino-script` as the `util.*` object described in `docs/scripting.md`, so a
template call and the equivalent `util.*` call in a script always behave identically, including
the exact wording of their errors.
