#!/usr/bin/env bash
# Cargo runner: each Tauri event loop must own a fresh process and data home.
set -euo pipefail
if [[ $EUID == 0 || $# != 1 || ! -x $1 ]]; then
    echo 'Run as an ordinary user with the desktop lib test executable.' >&2
    exit 2
fi
runner=$(dirname "$0")/isolated.sh
cases=(
    stopped::official_explicit_start_after_stop_and_reopen
    official_cold_profile_reaches_the_remembered_member_until_static_confirmation
    official_routed_switch_reverts_the_preference_and_routes_after_a_crash
    official_profile_activation_routed_preserves_both_profiles_through_undo
    official_profile_activation_managed_preserves_both_profiles_through_undo
    official_managed_profile_round_trip_preserves_the_original_route
    official_user_undo_rechecks_the_previous_build_and_keeps_the_live_route_on_conflict
    official_comparison_preserves_primary_and_reclaims_probes
    bundled_cases::official_bundled_stale_and_busy_preserve_stream_and_allow_retry
    bundled_cases::official_bundled_global_from_singbox
    bundled_cases::official_bundled_global_from_xray
    bundled_cases::official_bundled_publication_rejection_restores_xray
    bundled_cases::official_bundled_settings_write_failure_restores_xray
    bundled_cases::official_managed_profile_activation_to_bundled_mihomo_keeps_old_session_on_preflight_failure
    bundled_cases::official_singbox_to_bundled_mihomo_stable
    bundled_cases::official_xray_to_bundled_mihomo_exit_restores_source
    bundled_cases::official_xray_to_bundled_mihomo_wrong_choice_restores_source
    interrupted::official_bundled_interrupted_publishing
    interrupted::official_bundled_interrupted_draft
)
for boundary in before_write after_write observing reversed third_choice; do
    cases+=("interrupted::official_interrupted_$boundary" "interrupted::official_bundled_interrupted_$boundary")
done

for name in "${cases[@]}"; do
    home=$(mktemp -d "${TMPDIR:-/tmp}/zephyr-switch.XXXXXXXX")
    trap 'rm -rf -- "$home"' EXIT
    export XDG_DATA_HOME="$home/data" XDG_CONFIG_HOME="$home/config" XDG_CACHE_HOME="$home/cache"
    mkdir -p "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME"
    bash "$runner" --xvfb "$1" --ignored --exact --color never --test-threads=1 \
        "kernel::prepared::switch::live::$name" | tee "$home/result.log"
    grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored' "$home/result.log"
    rm -rf -- "$home"
    trap - EXIT
done
printf 'Verified %d isolated desktop switches\n' "${#cases[@]}"
