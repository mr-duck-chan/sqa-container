ARG NODE_TAG=lts-bookworm-slim
FROM oven/bun:1.4.5-slim AS tools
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
RUN printf '%s\n' '#!/bin/sh' \
    'out=$(mktemp -d) || exit 2' \
    'trap '\''rm -rf "$out"'\'' EXIT' \
    'jscpd --silent --reporters json --output "$out" --ignore "**/node_modules/**,**/*.json,**/*.sql,**/*.yaml,**/*.yml" "$@" > /dev/null || exit' \
    'cat "$out/jscpd-report.json"' > /usr/local/bin/sqa-jscpd \
    && chmod 755 /usr/local/bin/sqa-jscpd \
    && jscpd --version
