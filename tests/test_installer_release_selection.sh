#!/bin/bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

RELEASES_FIXTURE='[
    {"tag_name":"native-v0.0.32","draft":false,"prerelease":false},
    {"tag_name":"v1.20.49-rc.2","draft":false,"prerelease":true},
    {"tag_name":"v1.20.50","draft":true,"prerelease":false},
    {"tag_name":"v1.20.51","draft":false,"prerelease":true},
    {
        "prerelease": false,
        "body": "Release notes with braces } and an escaped quote \"",
        "assets": [{"tag_name":"v9.9.9","draft":true}],
        "draft": false,
        "tag_name": "v1.20.49"
    },
    {"tag_name":"v1.20.48","draft":false,"prerelease":false}
]'

curl() {
    if [[ $# -ne 2 || $1 != -fsSL ||
        $2 != 'https://api.github.com/repos/aidotmarket/vectoraiz/releases?per_page=50' ]]; then
        return 2
    fi
    printf '%s\n' "$RELEASES_FIXTURE"
}

check_compose_ref() (
    installer=$1
    expected_ref=$2
    set --

    # Run through Compose URL setup to avoid running the installation.
    config=$(sed '/^PREFERRED_PORTS=/,$d' "$installer")
    eval "$config"

    expected_url="https://raw.githubusercontent.com/aidotmarket/vectoraiz/$expected_ref/docker-compose.customer.yml"
    if [[ ${COMPOSE_URL:-} != "$expected_url" ]]; then
        printf 'FAIL %s expected %s, got %s\n' "$installer" "$expected_url" "${COMPOSE_URL:-<unset>}" >&2
        exit 1
    fi
    printf 'PASS %s selected %s\n' "$installer" "$expected_ref"
)

unset INSTALL_REF VECTORAIZ_VERSION VECTORAIZ_CHANNEL
for installer in installers/mac/install-mac.sh installers/linux/install-linux.sh; do
    check_compose_ref "$installer" v1.20.49
    RELEASES_FIXTURE='[{"tag_name":"native-v0.0.32","draft":false,"prerelease":false}]' \
        check_compose_ref "$installer" main
    VECTORAIZ_VERSION=v1.20.49-rc.2 check_compose_ref "$installer" v1.20.49-rc.2
    INSTALL_REF=pinned-ref VECTORAIZ_VERSION=v1.20.49-rc.2 check_compose_ref "$installer" pinned-ref
done
