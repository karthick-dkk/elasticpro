# Third-party code shipped in the UI

The UI ships unbundled and loads nothing from another origin (the Content-Security-Policy
allows `'self'` only). Third-party code it needs is copied into `ui/vendor/` and listed here,
so a reviewer can check each file against its upstream release.

| File | Library | Version | Licence | Upstream | sha256 of the shipped file |
| --- | --- | --- | --- | --- | --- |
| `ui/vendor/js-yaml.min.js` | js-yaml | 4.1.0 | MIT | https://github.com/nodeca/js-yaml (npm `js-yaml@4.1.0`, `dist/js-yaml.min.js`) | `45dc3dd03dc07a06705a2c2989b8c7f709013f04bd5386e3279d4e447f07ebd7` |

Checked on 2026-12-17: the shipped file is byte-for-byte the `dist/js-yaml.min.js` of the npm
package `js-yaml@4.1.0` (package integrity
`sha512-wpxZs9NoxZaJESJGIZTyDEaYpl0FKSA+FB9aJiyemKhMwkxQg63h4T1KJgUGHpTqPDNRcmmYLugrRjJlBtWvRA==`).
Used by `ui/js/core/config.js` to parse the YAML cluster configuration; loaded by
`ui/index.html` as a classic script (`window.jsyaml`), in the browser only.

## Checking

```bash
shasum -a 256 ui/vendor/js-yaml.min.js
# against upstream (in Docker, not on the host):
docker run --rm node:22-bookworm bash -c \
  'cd /tmp && npm pack js-yaml@4.1.0 >/dev/null && tar xzf js-yaml-4.1.0.tgz && sha256sum package/dist/js-yaml.min.js'
```

## Updating

Replace the file with the new release's `dist/js-yaml.min.js`, update the row above (version
and sha256), and run `node tools/check-ui.mjs` and `node tools/render-check.mjs` (Config page).
Nothing else in `ui/` is third-party: icons, styles and scripts are this project's own.
