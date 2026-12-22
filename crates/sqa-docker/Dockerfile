ARG NODE_TAG=lts-bookworm-slim
FROM oven/bun:1.5.0-slim AS tools
WORKDIR /opt/sqa
COPY tools/package.json tools/bun.lock ./
RUN bun install --frozen-lockfile --ignore-scripts

FROM node:${NODE_TAG}
COPY --from=tools /usr/local/bin/bun /usr/local/bin/bun
COPY --from=tools /opt/sqa /opt/sqa
# Expose tsrs while keeping the Oxlint wrapper first.
ENV PATH="${PATH}:/opt/sqa/node_modules/.bin"
# Oxlint uses the nearest config. Keep the fallback outside the /workspace volume.
COPY tools/oxlint/.oxlintrc.json /.oxlintrc.json
# Bun can exit before flushing large diagnostics to a pipe.
RUN printf '%s\n' '#!/bin/sh' \
    'out=$(mktemp) || exit 2' \
    'trap '\''rm -f "$out"'\'' EXIT' \
    '/usr/local/bin/bun --bun /opt/sqa/node_modules/oxlint/bin/oxlint "$@" > "$out"' \
    'status=$?' \
    'cat "$out" || exit 2' \
    'exit "$status"' > /usr/local/bin/oxlint \
    && chmod 755 /usr/local/bin/oxlint \
    && oxlint --version && tsrs --version
# jscpd only writes JSON to a directory; print it so `check` can parse stdout.
# It honors .gitignore only inside a Git repository, which the lab is not, so list the build output.
# `*` also matches `/` here: `**/.*/**` would drop every file, because paths start with `./`.
RUN printf '%s\n' '#!/bin/sh' \
    'out=$(mktemp -d) || exit 2' \
    'trap '\''rm -rf "$out"'\'' EXIT' \
    'jscpd --silent --reporters json --output "$out" --ignore "**/node_modules/**,**/.[!./]*/**,**/dist/**,**/build/**,**/out/**,**/coverage/**,**/*.json,**/*.sql,**/*.yaml,**/*.yml,**/*.test.*,**/*.spec.*,**/test/**,**/tests/**,**/__tests__/**" "$@" > /dev/null || exit' \
    'cat "$out/jscpd-report.json"' > /usr/local/bin/sqa-jscpd \
    && chmod 755 /usr/local/bin/sqa-jscpd \
    && jscpd --version
# bun audit needs a bun.lock; build one outside the workspace from the project's own lockfile.
# shortcut: only the root package.json is copied, so workspaces (monorepos) fail; copy members if needed.
RUN printf '%s\n' '#!/bin/sh' \
    '[ -f package.json ] || { echo "{}"; exit 0; }' \
    'out=$(mktemp -d) || exit 2' \
    'trap '\''rm -rf "$out"'\'' EXIT' \
    'for f in package.json package-lock.json yarn.lock pnpm-lock.yaml bun.lock; do [ ! -f "$f" ] || cp "$f" "$out" || exit 2; done' \
    'cd "$out" && bun install --lockfile-only --ignore-scripts >&2 || exit 2' \
    '[ -f bun.lock ] || { echo "{}"; exit 0; }' \
    'exec bun audit --json' > /usr/local/bin/sqa-audit \
    && chmod 755 /usr/local/bin/sqa-audit
RUN printf '%s\n' '#!/bin/sh' \
    '[ -f package.json ] || { echo "{\"issues\":[]}"; exit 0; }' \
    '# Raw transfer needs a buffer larger than the lab memory limit; parsing then fails silently.' \
    'KNIP_DISABLE_RAW_TRANSFER=1 exec knip --reporter json --no-progress --no-exit-code "$@"' > /usr/local/bin/sqa-knip \
    && chmod 755 /usr/local/bin/sqa-knip \
    && knip --version
RUN printf '%s\n' '{"rules":[{"id":"@secretlint/secretlint-rule-preset-recommend"}]}' \
    > /opt/sqa/secretlintrc.json \
    && printf '%s\n' '**/*.test.*' '**/*.spec.*' '**/test/**' '**/tests/**' '**/__tests__/**' \
    > /opt/sqa/secretlintignore \
    && secretlint --version
COPY tools/bin/sqa-deps.cjs /usr/local/bin/sqa-deps
COPY tools/bin/sqa-rsc.cjs /usr/local/bin/sqa-rsc
COPY tools/bin/sqa-env.cjs /usr/local/bin/sqa-env
COPY tools/bin/sqa-build.cjs /usr/local/bin/sqa-build
COPY tools/bin/sqa-load.cjs /usr/local/bin/sqa-load
RUN chmod 755 /usr/local/bin/sqa-deps /usr/local/bin/sqa-rsc /usr/local/bin/sqa-env /usr/local/bin/sqa-build /usr/local/bin/sqa-load
# The runner's output goes to stderr; stdout only carries the JSON result for `check`.
RUN printf '%s\n' '#!/bin/sh' \
    '[ -f package.json ] || { echo "{\"ran\":false}"; exit 0; }' \
    'node -e '\''const t=require("./package.json").scripts?.test; process.exit(t && !t.includes("no test specified") ? 0 : 3)'\''' \
    '# Only 3 means "no script": an unreadable package.json must not pass as such.' \
    'case $? in 0) ;; 3) echo "{\"ran\":false}"; exit 0 ;; *) exit 2 ;; esac' \
    'bun run test >&2' \
    'echo "{\"ran\":true,\"code\":$?}"' > /usr/local/bin/sqa-test \
    && chmod 755 /usr/local/bin/sqa-test
