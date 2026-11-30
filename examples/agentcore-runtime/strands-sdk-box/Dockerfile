ARG RUNTIME_BASE_IMAGE=public.ecr.aws/amazonlinux/amazonlinux:2023
FROM ${RUNTIME_BASE_IMAGE}

RUN dnf install -y --allowerasing ca-certificates python3.13 tar gzip shadow-utils \
    && dnf clean all

# The box CLI, with the packs and policies that ship with it, and @box/stash.
ARG BOX_VERSION=v0.3.1
ARG BOX_SHA256=741d7f33db01e77974dd8c93c724de737e57b39b82fa03344933527e7e2b06d5
RUN curl -fsSLo /tmp/box.tgz "https://github.com/strands-agents/box/releases/download/${BOX_VERSION}/box-cli-${BOX_VERSION}-aarch64-unknown-linux-gnu.tar.gz" \
    && echo "${BOX_SHA256}  /tmp/box.tgz" | sha256sum -c - \
    && mkdir -p /opt/box && tar -xzf /tmp/box.tgz -C /opt/box && rm /tmp/box.tgz
COPY box/packs/stash/ /opt/box/resources/packs/stash/

# The packages go in a venv, whose site-packages the strands-agent pack gives the agent. The
# strands-stash wheel puts the stash binary in the venv's bin.
ARG AGENTCORE_VERSION
ARG STASH_STRANDS_VERSION
ARG STASH_VERSION
ARG STRANDS_VERSION
RUN test -n "${AGENTCORE_VERSION}" \
    && test -n "${STASH_STRANDS_VERSION}" \
    && test -n "${STASH_VERSION}" \
    && test -n "${STRANDS_VERSION}" \
    && python3.13 -m venv /opt/venv \
    && /opt/venv/bin/pip install --no-cache-dir \
      "bedrock-agentcore==${AGENTCORE_VERSION}" \
      "strands-stash==${STASH_VERSION}" \
      "strands-stash-memory-manager==${STASH_STRANDS_VERSION}" \
      "strands-agents==${STRANDS_VERSION}" \
    && ln -s /opt/venv/bin/stash /usr/local/bin/stash \
    && stash --version && /opt/box/box --version

# Box keeps its runs in the agent's home, and runs only a profile file that its user owns.
RUN useradd --create-home --home-dir /home/agent --uid 1000 agent \
    && install -d -o agent -g agent /home/agent/.strands /home/agent/.strands/box \
    && install -d /home/agent/.strands/box/packs /opt/stash-runtime

COPY box/packs/strands-agent/ /home/agent/.strands/box/packs/strands-agent/
COPY app.py runtime_stash.py stash.template.toml /opt/stash-runtime/
COPY --chown=agent:agent box/profile.toml box/policy.dw /opt/stash-runtime/box/

ENV HOME=/home/agent
WORKDIR /opt/stash-runtime
EXPOSE 8080
USER agent

CMD ["/opt/venv/bin/python3", "/opt/stash-runtime/app.py"]
