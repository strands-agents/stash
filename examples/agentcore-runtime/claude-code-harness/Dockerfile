ARG RUNTIME_BASE_IMAGE=public.ecr.aws/amazonlinux/amazonlinux:2023
FROM ${RUNTIME_BASE_IMAGE}

RUN dnf install -y --allowerasing \
      ca-certificates findutils git nodejs22 nodejs22-npm python3.13 shadow-utils which \
    && dnf clean all \
    && ln -s /usr/bin/node-22 /usr/local/bin/node \
    && ln -s /usr/bin/npm-22 /usr/local/bin/npm \
    && ln -s /usr/bin/npx-22 /usr/local/bin/npx

ARG CLAUDE_CODE_VERSION
ARG STASH_VERSION
RUN test -n "${CLAUDE_CODE_VERSION}" \
    && test -n "${STASH_VERSION}" \
    && npm install --global \
      "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}" \
      "@strands-agents/stash@${STASH_VERSION}" \
    && claude --version \
    && stash --version

RUN useradd --create-home --home-dir /home/agent --uid 1000 agent \
    && mkdir -p /opt/stash-runtime /workspace \
    && chown agent:agent /opt/stash-runtime /workspace

COPY --chown=agent:agent \
  healthcheck.py \
  prepare_stash.py \
  run-claude.sh \
  run-with-stash.sh \
  stash.template.toml \
  /opt/stash-runtime/

RUN chmod 0755 \
      /opt/stash-runtime/healthcheck.py \
      /opt/stash-runtime/prepare_stash.py \
      /opt/stash-runtime/run-claude.sh \
      /opt/stash-runtime/run-with-stash.sh

ENV HOME=/home/agent
ENV CLAUDE_CODE_USE_BEDROCK=1
ENV DISABLE_AUTOUPDATER=1
WORKDIR /workspace
EXPOSE 8080
USER agent

CMD ["python3", "/opt/stash-runtime/healthcheck.py"]
