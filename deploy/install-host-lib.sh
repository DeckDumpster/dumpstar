#!/usr/bin/env bash
# Host guard for dumpstar's installers (sp-3ti7hb).
#
# law-no-product-service-runs-on-the-spira-host: a product's installer refuses to
# install on any host but its declared production host. deploy/setup.sh (without
# --test) and deploy/deploy.sh call dumpstar_install_host_guard before they build an
# image or write a unit. The declaration is deploy/prod-host, committed, read and
# never derived; a missing or empty one refuses. The host name is the machine's own
# (`hostname`); there is no override.

dumpstar_install_host_guard() {
    local lib_dir declared here
    lib_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    local file="$lib_dir/prod-host"
    here="$(hostname 2>/dev/null || true)"
    declared=""
    if [ -f "$file" ]; then
        declared="$(grep -v '^[[:space:]]*#' "$file" | tr -d '[:space:]' || true)"
    fi
    if [ -z "$declared" ]; then
        echo "ERROR: ${file} is missing or empty: dumpstar's production host is not declared, so nothing is installed." >&2
        echo "       Fix: declare the host in ${file}." >&2
        return 1
    fi
    if [ "$here" != "$declared" ]; then
        echo "ERROR: refusing to install dumpstar on host '${here}': the declared production host is '${declared}' (declared in ${file})." >&2
        echo "       Exit: install a throwaway instance with 'bash deploy/setup.sh <name> --test', or run this on '${declared}'." >&2
        return 1
    fi
}
