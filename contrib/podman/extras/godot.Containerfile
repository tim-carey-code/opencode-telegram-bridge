# Godot on top of the base image, for Godot projects: the agent can import the project and run its tests headless,
# the same way a GitHub Actions workflow would, e.g. with gdUnit4:
#
#   godot --headless --path . --import
#   godot --headless --path . -s res://addons/gdUnit4/bin/GdUnitCmdTool.gd -a res://tests --ignoreHeadlessMode -c
#
# Build (after the base image):
#   podman build -t localhost/opencode-guest-godot:latest -f contrib/podman/extras/godot.Containerfile contrib/podman
#
# Match GODOT_VERSION to the project's (its CI workflow or project.godot), and GODOT_SHA512 to the line for
# Godot_v<version>-stable_linux.<arch>.zip in that release's SHA512-SUMS.txt.

ARG BASE=localhost/opencode-guest:latest
FROM ${BASE}

ARG GODOT_VERSION=4.7.2
ARG GODOT_SHA512_X86_64=9aa00f7a605200940bce3027a567b782f49bd8e940dd06ae9e987bd65aee1b1467edd56ed84fcdcbdd44354bf613bdbb4e5d2913e925850368e150c59ed54c65
ARG GODOT_SHA512_ARM64=dd59918da086bd49bde2f5450b5e567ff8650cbde9abbd7b8f4ca1197ff8c609baa38834666d032deafb47099078d7822279e2a0e06e5665745468f26533e7e2

USER root
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends fontconfig \
    && rm -rf /var/lib/apt/lists/*

RUN set -eu; \
    case "$(uname -m)" in \
        x86_64) arch=x86_64; sum="${GODOT_SHA512_X86_64}" ;; \
        aarch64) arch=arm64; sum="${GODOT_SHA512_ARM64}" ;; \
        *) echo "no Godot build for $(uname -m)" >&2; exit 1 ;; \
    esac; \
    zip="Godot_v${GODOT_VERSION}-stable_linux.${arch}.zip"; \
    curl -fsSL -o "/tmp/${zip}" "https://github.com/godotengine/godot/releases/download/${GODOT_VERSION}-stable/${zip}"; \
    echo "${sum}  /tmp/${zip}" | sha512sum -c -; \
    unzip -q "/tmp/${zip}" -d /tmp/godot; \
    install -m 0755 "/tmp/godot/Godot_v${GODOT_VERSION}-stable_linux.${arch}" /usr/local/bin/godot; \
    rm -rf /tmp/godot "/tmp/${zip}"; \
    godot --headless --version

USER agent
LABEL io.github.opencode-telegram.godot-version="${GODOT_VERSION}"
