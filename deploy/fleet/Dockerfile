# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
FROM debian@sha256:3783cc01769c7b2b1b83a5c5ad96c815348e28ed7da68e2e3687004faa906251

ARG SOURCE_REVISION
LABEL org.opencontainers.image.revision="${SOURCE_REVISION}"

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        bash bubblewrap ca-certificates coreutils git jq libssl3 python3 util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 dsh \
    && useradd --uid 1000 --gid 1000 --home-dir /data --no-create-home dsh \
    && install -d -o 1000 -g 1000 /data /workspace \
    && install -d /pdlc-kit/skills

COPY --from=fleet-cli-source /usr/local/bin/task-tracker /usr/local/bin/cicd-cli /usr/local/bin/wiki /usr/local/bin/project-workflow /usr/local/bin/
COPY --from=workspace-operator-runtime /opt/pdlc-workspace /opt/pdlc-workspace
COPY --from=research-cli-source /usr/local/bin/fleet-control /usr/local/bin/fleet-control
COPY --from=dsh-native --chmod=0755 /dsh-rs /usr/local/bin/dsh-rs

ENV HOME=/data PYTHONDONTWRITEBYTECODE=1
USER 1000:1000
WORKDIR /workspace
RUN --network=none dsh-rs --version \
    && task-tracker --help >/dev/null \
    && task-tracker attachment list --help | grep -F -- '--offset' >/dev/null \
    && task-tracker attachment list --help | grep -F -- '--limit' >/dev/null \
    && task-tracker decomposition save --help >/dev/null \
    && cicd-cli pr checks --help | grep -F -- '--offset' >/dev/null \
    && cicd-cli artifact download --help | grep -F -- '--output' >/dev/null \
    && cicd-cli pr merge --help >/dev/null \
    && cicd-cli repository compare --help >/dev/null \
    && wiki --help >/dev/null \
    && project-workflow --version >/dev/null \
    && project-workflow step --help | grep -F -- '--background-run' >/dev/null \
    && project-workflow history --help | grep -F -- '--background-run' >/dev/null \
    && fleet-control background findings --help >/dev/null \
    && test ! -w /opt/pdlc-workspace/bin/pdlc-dev-workspace-operator \
    && /opt/pdlc-workspace/bin/pdlc-dev-workspace-operator --help >/dev/null

ENTRYPOINT ["/usr/local/bin/dsh-rs", "--profile", "fleet", "--fleet-descriptor", "/etc/dsh/fleet.json"]
