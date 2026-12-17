ARG NODE_TAG=lts-bookworm-slim
FROM oven/bun:1.4.5-slim AS tools
WORKDIR /opt/sqa
RUN echo '{}' > package.json && bun add --ignore-scripts --exact oxlint@1.98.0

FROM node:${NODE_TAG}
COPY --from=tools /usr/local/bin/bun /usr/local/bin/bun
COPY --from=tools /opt/sqa /opt/sqa
RUN printf '%s\n' '#!/bin/sh' 'exec /usr/local/bin/bun --bun /opt/sqa/node_modules/oxlint/bin/oxlint "$@"' > /usr/local/bin/oxlint \
    && chmod 755 /usr/local/bin/oxlint \
    && oxlint --version
