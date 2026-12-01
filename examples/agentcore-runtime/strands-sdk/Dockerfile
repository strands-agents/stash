ARG RUNTIME_BASE_IMAGE=public.ecr.aws/amazonlinux/amazonlinux:2023
FROM ${RUNTIME_BASE_IMAGE}

RUN dnf install -y --allowerasing ca-certificates nodejs22 nodejs22-npm python3.13 shadow-utils \
    && dnf clean all \
    && ln -s /usr/bin/node-22 /usr/local/bin/node \
    && ln -s /usr/bin/npm-22 /usr/local/bin/npm

ARG AGENTCORE_VERSION
ARG STASH_STRANDS_VERSION
ARG STASH_VERSION
ARG STRANDS_VERSION
RUN test -n "${AGENTCORE_VERSION}" \
    && test -n "${STASH_STRANDS_VERSION}" \
    && test -n "${STASH_VERSION}" \
    && test -n "${STRANDS_VERSION}" \
    && npm install --global "@strands-agents/stash@${STASH_VERSION}" \
    && python3.13 -m ensurepip \
    && python3.13 -m pip install --no-cache-dir \
      "bedrock-agentcore==${AGENTCORE_VERSION}" \
      "strands-stash-memory-manager==${STASH_STRANDS_VERSION}" \
      "strands-agents==${STRANDS_VERSION}" \
    && stash --version

RUN useradd --create-home --home-dir /home/agent --uid 1000 agent \
    && mkdir -p /opt/stash-runtime \
    && chown agent:agent /opt/stash-runtime

COPY --chown=agent:agent app.py runtime_stash.py stash.template.toml /opt/stash-runtime/

ENV HOME=/home/agent
WORKDIR /opt/stash-runtime
EXPOSE 8080
USER agent

CMD ["python3.13", "/opt/stash-runtime/app.py"]
