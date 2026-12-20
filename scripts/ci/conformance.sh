#!/usr/bin/env bash
#
# conformance.sh - build example plugins and run the format validators on
# every bundle: clap-validator on .clap, the VST3 SDK validator and
# pluginval on .vst3. Set PLUGINVAL_GUI=1 on a runner with a display.
#
#   scripts/ci/conformance.sh [example-package ...]
#
# With no arguments it checks one plugin of each shape: an effect, an
# instrument, a sidechain effect and a multi-port note plugin. Validators
# come from PATH or from CLAP_VALIDATOR, VST3_VALIDATOR and PLUGINVAL.
# PLUGINVAL_STRICTNESS defaults to 5. Every validator runs on every bundle
# before the script fails, so one run shows every failure.

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

CARGO_MOOSE=${CARGO_MOOSE:-cargo-moose}
CLAP_VALIDATOR=${CLAP_VALIDATOR:-clap-validator}
VST3_VALIDATOR=${VST3_VALIDATOR:-validator}
PLUGINVAL=${PLUGINVAL:-pluginval}
STRICTNESS=${PLUGINVAL_STRICTNESS:-5}
pluginval_args=(--validate-in-process)
if [[ ${PLUGINVAL_GUI:-0} != 1 ]]; then pluginval_args+=(--skip-gui-tests); fi

if [[ $# -gt 0 ]]; then
    examples=("$@")
else
    examples=(moose-example-gain moose-example-synth moose-example-sidechain moose-example-multiport)
fi

expected=${#examples[@]}
if (( expected == 0 )); then
    echo "::error::no example plugins selected for conformance validation" >&2
    exit 1
fi

for tool in "$CARGO_MOOSE" "$CLAP_VALIDATOR" "$VST3_VALIDATOR" "$PLUGINVAL"; do
    [[ -x "$tool" ]] || command -v "$tool" >/dev/null || { echo "::error::$tool not found" >&2; exit 1; }
done

clap=()
vst3=()
for example in "${examples[@]}"; do
    log=$("$CARGO_MOOSE" moose build -p "$example" --clap --vst3 2>&1) || {
        echo "$log" >&2
        echo "::error::build failed: $example" >&2
        exit 1
    }
    log=${log//$'\r'/}
    clap_matches=()
    vst3_matches=()
    while IFS= read -r path; do [[ -n "$path" ]] && clap_matches+=("$path"); done < <(sed -nE 's/^ +CLAP: (.*)$/\1/p' <<<"$log")
    while IFS= read -r path; do [[ -n "$path" ]] && vst3_matches+=("$path"); done < <(sed -nE 's/^ +VST3: (.*)$/\1/p' <<<"$log")
    if (( ${#clap_matches[@]} != 1 || ${#vst3_matches[@]} != 1 )) \
        || [[ ! -e "${clap_matches[0]}" || ! -e "${vst3_matches[0]}" ]]; then
        echo "$log" >&2
        echo "::error::expected exactly one existing CLAP and one existing VST3 bundle for $example (got ${#clap_matches[@]} CLAP, ${#vst3_matches[@]} VST3)" >&2
        exit 1
    fi
    clap+=("${clap_matches[0]}")
    vst3+=("${vst3_matches[0]}")
done

if (( ${#clap[@]} != expected || ${#vst3[@]} != expected )); then
    echo "::error::bundle count mismatch: expected $expected CLAP and $expected VST3, got ${#clap[@]} CLAP and ${#vst3[@]} VST3" >&2
    exit 1
fi

failed=()
clap_checked=0
vst3_checked=0
pluginval_checked=0
check() {
    local name=$1; shift
    echo "::group::$name"
    if "$@"; then
        echo "::endgroup::"
    else
        echo "::endgroup::"
        echo "::error::$name failed"
        failed+=("$name")
    fi
}

for bundle in "${clap[@]}"; do
    check "clap-validator $(basename "$bundle")" "$CLAP_VALIDATOR" validate "$bundle"
    (( clap_checked += 1 ))
done
for bundle in "${vst3[@]}"; do
    check "vst3 validator $(basename "$bundle")" "$VST3_VALIDATOR" "$bundle"
    (( vst3_checked += 1 ))
    check "pluginval $(basename "$bundle")" "$PLUGINVAL" --strictness-level "$STRICTNESS" \
        "${pluginval_args[@]}" --validate "$bundle"
    (( pluginval_checked += 1 ))
done

if (( clap_checked != expected || vst3_checked != expected || pluginval_checked != expected )); then
    echo "::error::validation count mismatch: expected $expected each, checked clap=$clap_checked vst3=$vst3_checked pluginval=$pluginval_checked" >&2
    exit 1
fi

echo "checked ${#clap[@]} CLAP and ${#vst3[@]} VST3 bundles"
if [[ ${#failed[@]} -gt 0 ]]; then
    printf 'FAILED: %s\n' "${failed[@]}" >&2
    exit 1
fi
