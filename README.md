# LanguageTool LSP

Rust language server for LanguageTool-backed diagnostics and quick fixes.

## Workspace

- `crates/languagetool-client`: checked-in Rust client generated from the official LanguageTool Swagger document.
- `crates/languagetool-lsp`: LSP server using `tower-lsp-server` and the generated client crate.

## Configuration

Configuration is split in two: initialization options, which are read once at
startup, and settings, which the server pulls from the client and which can
change at any time.

### Initialization options

Changing these requires restarting the server.

| Option | Default | Description |
| --- | --- | --- |
| `backend` | `{ "type": "custom" }` | Which LanguageTool server to use, see below. |
| `projectConfigPath` | `.zed/languagetool.json` | Project config file, relative to the workspace root or absolute. |

`backend` is one of:

- `{ "type": "custom", "url": "http://localhost:8081", "timeoutMs": 10000 }`:
  a self-hosted LanguageTool server. `url` and `timeoutMs` are optional and
  default to the values shown.
- `{ "type": "cloud", "username": "...", "apiKey": "...", "timeoutMs": 20000 }`:
  the hosted API at `https://api.languagetool.org`. `username` and `apiKey` are
  only sent when both are set; `timeoutMs` is optional and defaults to the value
  shown.

### Settings

The server pulls these with `workspace/configuration` (section `languagetool`)
after startup and pulls them again on every `workspace/didChangeConfiguration`.
Each pull replaces the previous settings, so a key that is removed reverts to its
default. Clients without `workspace/configuration` support can instead push
`{ "languagetool": { ... } }` in `didChangeConfiguration`. Keys that are not
settings are ignored, so `backend` and `projectConfigPath` have no effect here.

Checks wait for the first valid settings (`null` counts, as the defaults).
Until then every failure (the request times out, fails or returns no value, or
the settings are invalid) is shown as an error and keeps checks paused; they
resume with the first valid settings, and a configuration change triggers
another pull. Once valid settings have been received, a later failure is shown
as an error too and the previous settings stay in effect. Clients that can only
push settings start on the defaults immediately; invalid settings pushed later
are shown as an error and ignored.

| Setting | Default |
| --- | --- |
| `language` | `"en-US"` |
| `motherTongue` | unset |
| `preferredVariants` | `[]` |
| `disabledRules` | `[]` |
| `disabledCategories` | `[]` |
| `enabledRules` | `[]` |
| `enabledCategories` | `[]` |
| `level` | unset (`"default"` or `"picky"`) |
| `checkOnOpen` | `true` |
| `checkOnSave` | `true` |
| `checkWhileTyping` | `true` |
| `debounceMs` | `750` |
| `defaultDiagnosticSeverity` | `"hint"` (`"error"`, `"warning"`, `"information"` or `"hint"`) |
| `diagnosticSeverityOverrides` | `{}` (category id to severity) |
| `maxReplacements` | `8` |
| `ignoredWords` | `[]` |

The project config file holds `ignored_words`, `disabled_rules` and
`disabled_categories`. Its entries are merged into the matching settings. The
code actions "Ignore word", "Disable rule" and "Disable category" write to it.

### Migrating

Check options in `initialization_options` (such as `language` or
`checkOnSave`) are no longer read and the server logs a warning for them. Move
them to `settings`.

### Zed

```json
{
  "lsp": {
    "languagetool": {
      "initialization_options": {
        "backend": { "type": "custom", "url": "http://localhost:8081" },
        "projectConfigPath": ".zed/languagetool.json"
      },
      "settings": {
        "language": "de-DE",
        "checkWhileTyping": false,
        "ignoredWords": ["Zed"]
      }
    }
  }
}
```

## Generate Client

The official Swagger document is checked in at `openapi/languagetool-swagger.json`.

Regenerate the client with cargo-make:

```sh
cargo make generate-client
```

## Verify

```sh
cargo make check
```
