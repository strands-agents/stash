FROM --platform=$BUILDPLATFORM public.ecr.aws/docker/library/python:3.12-slim-trixie AS dependencies

RUN pip install --no-cache-dir \
    --target /opt/python \
    --platform manylinux2014_aarch64 \
    --implementation cp \
    --python-version 3.12 \
    --abi cp312 \
    --only-binary=:all: \
    bedrock-agentcore==1.9.1 \
    deepagents==0.7.53 \
    langchain==1.6.0 \
    langgraph==1.3.3 \
    mcp==2.3.0 \
    strands-agents==1.66.0 \
    typing-extensions==4.16.0

FROM --platform=$BUILDPLATFORM public.ecr.aws/debian/debian:trixie-slim AS s3fs

RUN dpkg --add-architecture arm64 \
    && apt-get update \
    && apt-get install --yes --download-only --no-install-recommends \
        fuse3:arm64 \
        s3fs:arm64 \
    && mkdir /arm64-root \
    && for package in /var/cache/apt/archives/*.deb; do \
        dpkg-deb --extract "${package}" /arm64-root; \
    done

FROM public.ecr.aws/docker/library/python:3.12-slim-trixie

WORKDIR /opt/stash-test

ARG AWS_REGION=us-west-2
ENV PYTHONUNBUFFERED=1 \
    PYTHONPATH=/opt/python \
    HOME=/tmp \
    DOCKER_CONTAINER=1 \
    STASH_BIN=/opt/stash/bin/stash \
    STASH_CONFIG_TEMPLATE=/opt/stash-test/stash.toml \
    STASH_CONFIG=/tmp/stash-runtime.toml \
    AWS_REGION=${AWS_REGION} \
    AWS_DEFAULT_REGION=${AWS_REGION}

COPY --from=dependencies /opt/python /opt/python
COPY --from=s3fs /arm64-root /
COPY stash_strands /opt/python/stash_strands
COPY stash_langgraph /opt/python/stash_langgraph
COPY stash /opt/stash/bin/stash
COPY agent.py stash.toml ./

EXPOSE 8080
CMD ["python", "/opt/stash-test/agent.py"]
