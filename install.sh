#!/usr/bin/env bash
# ==============================================================================
# install.sh — Interactive 3-Step TUI & Idempotent Arch Installer for soopr
# ==============================================================================
set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# This runs before dependency installation, even on a minimal Arch system.
VERSION=$(awk -F'"' '
    /^[[:space:]]*\[/ { package = ($0 ~ /^[[:space:]]*\[workspace\.package\]/) }
    package && /^[[:space:]]*version[[:space:]]*=[[:space:]]*"/ { print $2; exit }
' "$REPO_ROOT/Cargo.toml")
if [[ ! $VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][a-zA-Z0-9.+-]+)?$ ]]; then
    echo "Cannot read workspace.package.version from Cargo.toml" >&2
    exit 1
fi
PREFIX="${PREFIX:-/usr/local}"
DESTDIR="${DESTDIR:-}"
SKIP_BUILD=0
SKIP_DEPS=0
BOOTSTRAP_USER=0
UPDATE_CONFIGS=0
NON_INTERACTIVE=0
FORCE_INTERACTIVE="${SOOPR_FORCE_TUI:-0}"
DRY_RUN=0
DETECT_ONLY=0

PROFILE="recommended"
PROFILE_EXPLICIT=0
BINARY_SOURCE="auto"
PRESET="dark"
PRESET_EXPLICIT=0
RELEASE_TAG="${SOOPR_RELEASE_TAG:-v${VERSION}}"
RELEASE_BASE_URL="${SOOPR_RELEASE_BASE_URL:-}"

# Custom component toggles (1 = enabled, 0 = disabled)
COMP_NOTIFS_LOCK=1
COMP_PANELS=1
COMP_SETTINGS_SWAP=1
COMP_SOOPY=1
COMP_CURSORS=1

usage() {
    cat <<EOF
Usage: ./install.sh [OPTIONS]

Interactive 3-step TUI installer (with gum or pure-Bash ANSI fallback) and
non-interactive batch installer for the soopr v${VERSION} Wayland desktop on Arch Linux.
Every profile automatically installs soopr-greeter (greetd on VT1). On systemd,
the installer disables conflicting display managers and enables greetd for the
next boot without stopping this session. Staging and non-systemd runs write
the login files without changing accounts or services.

Options:
  --prefix <DIR>             Installation prefix for binaries (default: /usr/local, or set PREFIX)
  --destdir <DIR>            Staging root for package builders (default: empty, or set DESTDIR)
  --profile <NAME>           Installation profile: recommended | minimal | custom (default: recommended)
  --prebuilt                 Look for a release archive and checksum, falling back to a local build if unavailable
  --source                   Build binaries locally from source via cargo
  --preset <NAME>            Default theme preset: dark | light | mocha | latte
  --release-tag <TAG>        Release tag for --prebuilt downloads (default: v${VERSION})
  --release-url <BASE_URL>   Override release asset base URL (for mirrors or local testing)
  --non-interactive, -y      Disable interactive TUI prompts even when connected to a TTY
  --interactive              Force interactive 3-step TUI mode
  --dry-run                  Preview detected hardware and planned actions without modifying the system
  --detect-hardware          Print auto-detected hardware summary and predicted performance tier, then exit
  --skip-deps                Skip pacman (requires preinstalled dependencies including greetd)
  --skip-build               Use pre-built binaries in target/release/ without invoking cargo
  --bootstrap-user           Seed missing user configs via sooprctl init (~/.config/soopr/)
  --update-configs           Refresh managed defaults including Kitty, Fish and Fastfetch with .bak backups
  -h, --help                 Show this help message
EOF
}

normalize_preset() {
    local raw="${1,,}"
    case "${raw}" in
        dark) echo "dark" ;;
        light) echo "light" ;;
        mocha|catppuccin-mocha) echo "catppuccin-mocha" ;;
        latte|catppuccin-latte) echo "catppuccin-latte" ;;
        *)
            echo "install.sh: invalid preset '$1' (expected dark, light, mocha, or latte)" >&2
            exit 1
            ;;
    esac
}

apply_profile_flags() {
    case "$1" in
        recommended)
            COMP_NOTIFS_LOCK=1
            COMP_PANELS=1
            COMP_SETTINGS_SWAP=1
            COMP_SOOPY=1
            COMP_CURSORS=1
            ;;
        minimal)
            COMP_NOTIFS_LOCK=0
            COMP_PANELS=0
            COMP_SETTINGS_SWAP=0
            COMP_SOOPY=0
            COMP_CURSORS=0
            ;;
        custom)
            ;;
        *)
            echo "install.sh: invalid profile '$1' (expected recommended, minimal, or custom)" >&2
            exit 1
            ;;
    esac
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --prefix)
            PREFIX="${2:?missing value for --prefix}"
            shift 2
            ;;
        --destdir)
            DESTDIR="${2:?missing value for --destdir}"
            shift 2
            ;;
        --profile)
            PROFILE="${2:?missing value for --profile}"
            PROFILE="${PROFILE,,}"
            PROFILE_EXPLICIT=1
            apply_profile_flags "${PROFILE}"
            shift 2
            ;;
        --prebuilt)
            BINARY_SOURCE="prebuilt"
            shift
            ;;
        --source)
            BINARY_SOURCE="source"
            shift
            ;;
        --preset)
            PRESET="$(normalize_preset "${2:?missing value for --preset}")"
            PRESET_EXPLICIT=1
            shift 2
            ;;
        --release-tag)
            RELEASE_TAG="${2:?missing value for --release-tag}"
            shift 2
            ;;
        --release-url)
            RELEASE_BASE_URL="${2:?missing value for --release-url}"
            shift 2
            ;;
        --non-interactive|-y)
            NON_INTERACTIVE=1
            shift
            ;;
        --interactive)
            FORCE_INTERACTIVE=1
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --detect-hardware)
            DETECT_ONLY=1
            shift
            ;;
        --skip-deps)
            SKIP_DEPS=1
            shift
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --bootstrap-user)
            BOOTSTRAP_USER=1
            shift
            ;;
        --update-configs)
            UPDATE_CONFIGS=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "install.sh: unknown option '$1'" >&2
            usage >&2
            exit 1
            ;;
    esac
done

if [[ -z "${RELEASE_BASE_URL}" ]]; then
    if [[ "${RELEASE_TAG}" == "latest" ]]; then
        RELEASE_BASE_URL="https://github.com/sooprde/soopr/releases/latest/download"
    else
        RELEASE_BASE_URL="https://github.com/sooprde/soopr/releases/download/${RELEASE_TAG}"
    fi
fi

# ------------------------------------------------------------------------------
# ANSI Styling & UI Engine (gum auto-detection + pure-Bash ANSI fallback)
# ------------------------------------------------------------------------------
UI_ENGINE="ansi"
if [[ "${SOOPR_NO_GUM:-0}" != "1" ]] && command -v gum >/dev/null 2>&1; then
    UI_ENGINE="gum"
fi

if [[ -z "${NO_COLOR:-}" && "${TERM:-}" != "dumb" && ( -t 1 || "${FORCE_INTERACTIVE}" == "1" ) ]]; then
    C_RESET=$'\033[0m'
    C_BOLD=$'\033[1m'
    C_DIM=$'\033[2m'
    C_ACCENT=$'\033[38;5;111m'
    C_GREEN=$'\033[38;5;114m'
    C_YELLOW=$'\033[38;5;221m'
    C_RED=$'\033[38;5;204m'
else
    C_RESET=""
    C_BOLD=""
    C_DIM=""
    C_ACCENT=""
    C_GREEN=""
    C_YELLOW=""
    C_RED=""
fi

TMP_STAGING=""
cleanup_all() {
    if [[ -n "${TMP_STAGING}" && -d "${TMP_STAGING}" ]]; then
        rm -rf -- "${TMP_STAGING}"
    fi
}
trap cleanup_all EXIT

log_step() {
    printf "%s==>%s %s%s%s\n" "${C_ACCENT}${C_BOLD}" "${C_RESET}" "${C_BOLD}" "$1" "${C_RESET}"
}

log_warn() {
    printf "%sinstall.sh: warning:%s %s\n" "${C_YELLOW}${C_BOLD}" "${C_RESET}" "$1" >&2
}

log_err() {
    printf "%sinstall.sh: error:%s %s\n" "${C_RED}${C_BOLD}" "${C_RESET}" "$1" >&2
}

run_cmd() {
    if [[ "${DRY_RUN}" -eq 1 ]]; then
        printf "  %s[dry-run]%s" "${C_DIM}" "${C_RESET}"
        printf " %q" "$@"
        printf "\n"
        return 0
    fi
    "$@"
}

# ------------------------------------------------------------------------------
# Hardware Auto-Detection & Performance Tier Classifier (matches performance.rs)
# ------------------------------------------------------------------------------
HW_CPU="Unknown CPU"
HW_CORES="1"
HW_RAM="Unknown RAM"
HW_GPU="Integrated / DRM Graphics"
HW_TIER_KEY="balanced"
HW_TIER_LABEL="Balanced"

classify_hardware_tier() {
    local cpu_lc="${1,,}"
    local gpu_lc="${2,,}"

    if [[ "${gpu_lc}" == *llvmpipe* || "${gpu_lc}" == *softpipe* || "${gpu_lc}" == *swrast* || \
          "${gpu_lc}" == *"software rasterizer"* || "${gpu_lc}" == *swiftshader* || "${gpu_lc}" == *lavapipe* || \
          "${cpu_lc}" == *celeron* || "${cpu_lc}" == *pentium* || "${cpu_lc}" == *atom* ]]; then
        HW_TIER_KEY="power_saver"
        HW_TIER_LABEL="Power Saver"
    elif [[ "${gpu_lc}" == *780m* || "${gpu_lc}" == *880m* || "${gpu_lc}" == *890m* || \
            "${gpu_lc}" == *"radeon rx"* || "${gpu_lc}" == *rtx* || \
            "${gpu_lc}" == *1002:15bf* || "${gpu_lc}" == *1002:1900* ]]; then
        HW_TIER_KEY="ultra"
        HW_TIER_LABEL="Ultra"
    elif [[ "${gpu_lc}" == *intel* && ( "${gpu_lc}" == *uhd* || "${gpu_lc}" == *"hd graphics"* || \
            "${gpu_lc}" == *gen9* || "${gpu_lc}" == *"gen 9"* || "${gpu_lc}" == *skylake* || \
            "${gpu_lc}" == *kabylake* || "${gpu_lc}" == *broadwell* ) ]]; then
        HW_TIER_KEY="balanced"
        HW_TIER_LABEL="Balanced"
    elif [[ "${cpu_lc}" == *"ryzen 7"* || "${cpu_lc}" == *"ryzen 9"* ]]; then
        HW_TIER_KEY="ultra"
        HW_TIER_LABEL="Ultra"
    elif [[ "${gpu_lc}" == *radeon* || "${gpu_lc}" == *nvidia* || "${gpu_lc}" == *gtx* || \
            "${gpu_lc}" == *iris* || "${gpu_lc}" == *"intel arc"* || \
            "${gpu_lc}" == *1002:* || "${gpu_lc}" == *10de:* || "${cpu_lc}" == *ryzen* ]]; then
        HW_TIER_KEY="performance"
        HW_TIER_LABEL="Performance"
    else
        HW_TIER_KEY="balanced"
        HW_TIER_LABEL="Balanced"
    fi
}

detect_hardware() {
    local cpuinfo="${SOOPR_PROC_CPUINFO:-/proc/cpuinfo}"
    local meminfo="${SOOPR_PROC_MEMINFO:-/proc/meminfo}"
    local drm_root="${SOOPR_SYS_DRM:-/sys/class/drm}"

    if [[ -n "${SOOPR_MOCK_CPU:-}" ]]; then
        HW_CPU="${SOOPR_MOCK_CPU}"
    elif [[ -r "${cpuinfo}" ]]; then
        local model=""
        model="$(awk -F: '/^(model name|Hardware|Processor)[[:space:]]*:/ { gsub(/^[[:space:]]+|[[:space:]]+$/, "", $2); if ($2 != "") { print $2; exit } }' "${cpuinfo}")"
        if [[ -n "${model}" ]]; then
            HW_CPU="${model}"
        fi
        local cores=""
        cores="$(awk '/^processor[[:space:]]*:/ { c++ } END { print c+0 }' "${cpuinfo}")"
        if [[ "${cores}" -gt 0 ]]; then
            HW_CORES="${cores}"
        fi
    fi
    if [[ "${HW_CORES}" == "1" ]] && command -v nproc >/dev/null 2>&1 && [[ -z "${SOOPR_PROC_CPUINFO:-}" ]]; then
        HW_CORES="$(nproc 2>/dev/null || echo 1)"
    fi

    if [[ -n "${SOOPR_MOCK_RAM:-}" ]]; then
        HW_RAM="${SOOPR_MOCK_RAM}"
    elif [[ -r "${meminfo}" ]]; then
        local mem_kb=""
        mem_kb="$(awk '/^MemTotal:/ { print $2; exit }' "${meminfo}")"
        if [[ -n "${mem_kb}" && "${mem_kb}" =~ ^[0-9]+$ ]]; then
            HW_RAM="$(awk -v kb="${mem_kb}" 'BEGIN { printf "%.1f GiB", kb / 1048576.0 }')"
        fi
    fi

    if [[ -n "${SOOPR_MOCK_GPU:-}" ]]; then
        HW_GPU="${SOOPR_MOCK_GPU}"
    elif command -v lspci >/dev/null 2>&1; then
        local pci_gpu=""
        pci_gpu="$(lspci 2>/dev/null | awk -F': ' '/(VGA compatible controller|3D controller|Display controller)/ { print $2; exit }')"
        if [[ -n "${pci_gpu}" ]]; then
            HW_GPU="${pci_gpu}"
        fi
    fi
    if [[ "${HW_GPU}" == "Integrated / DRM Graphics" && -d "${drm_root}" ]]; then
        local card vendor device
        for card in "${drm_root}"/card[0-9]*; do
            if [[ -r "${card}/device/vendor" && -r "${card}/device/device" ]]; then
                vendor="$(tr -d '[:space:]' < "${card}/device/vendor")"
                device="$(tr -d '[:space:]' < "${card}/device/device")"
                HW_GPU="DRM PCI ${vendor#0x}:${device#0x}"
                break
            fi
        done
    fi

    classify_hardware_tier "${HW_CPU}" "${HW_GPU}"
}

print_hardware_card() {
    if [[ "${UI_ENGINE}" == "gum" ]]; then
        gum style --border rounded --padding "0 2" --border-foreground 111 \
            "soopr v${VERSION} — Wayland Desktop Installer" \
            "" \
            "CPU              : ${HW_CPU} (${HW_CORES} threads)" \
            "Memory           : ${HW_RAM}" \
            "Graphics         : ${HW_GPU}" \
            "Predicted Tier   : ${HW_TIER_LABEL} (${HW_TIER_KEY})"
    else
        printf "\n%s╭──────────────────────────────────────────────────────────────────────╮%s\n" "${C_ACCENT}" "${C_RESET}"
        printf "%s│%s  %ssoopr v${VERSION}%s — Perceptual Glass Wayland Desktop for Arch Linux      %s│%s\n" \
            "${C_ACCENT}" "${C_RESET}" "${C_BOLD}" "${C_RESET}" "${C_ACCENT}" "${C_RESET}"
        printf "%s╰──────────────────────────────────────────────────────────────────────╯%s\n" "${C_ACCENT}" "${C_RESET}"
        printf "  %sCPU%s            : %s (%s threads)\n" "${C_BOLD}" "${C_RESET}" "${HW_CPU}" "${HW_CORES}"
        printf "  %sMemory%s         : %s\n" "${C_BOLD}" "${C_RESET}" "${HW_RAM}"
        printf "  %sGraphics%s       : %s\n" "${C_BOLD}" "${C_RESET}" "${HW_GPU}"
        printf "  %sPredicted Tier%s : %s%s%s (%s)\n\n" "${C_BOLD}" "${C_RESET}" "${C_GREEN}${C_BOLD}" "${HW_TIER_LABEL}" "${C_RESET}" "${HW_TIER_KEY}"
    fi
}

# ------------------------------------------------------------------------------
# Interactive Menu Primitives (gum + pure-Bash ANSI fallback)
# ------------------------------------------------------------------------------
UI_CHOICE_INDEX=0

ui_choose() {
    local header="$1"
    local default_idx="$2"
    shift 2
    local options=("$@")
    local count="${#options[@]}"
    local cur="${default_idx}"

    if [[ "${UI_ENGINE}" == "gum" ]]; then
        local picked=""
        picked="$(gum choose --header "${header}" --selected "${options[${default_idx}]}" "${options[@]}")"
        local i
        for ((i = 0; i < count; i++)); do
            if [[ "${options[$i]}" == "${picked}" ]]; then
                UI_CHOICE_INDEX="${i}"
                return 0
            fi
        done
        UI_CHOICE_INDEX="${default_idx}"
        return 0
    fi

    printf "%s%s%s\n" "${C_BOLD}" "${header}" "${C_RESET}"
    if [[ ! -t 0 ]]; then
        local i line=""
        for ((i = 0; i < count; i++)); do
            local mark=" "
            [[ "${i}" -eq "${cur}" ]] && mark=">"
            printf "  %s [%d] %s\n" "${mark}" "$((i + 1))" "${options[$i]}"
        done
        printf "Select [1-%d] (default %d): " "${count}" "$((cur + 1))"
        if IFS= read -r line; then
            line="${line//[[:space:]]/}"
            if [[ "${line}" =~ ^[0-9]+$ ]] && (( line >= 1 && line <= count )); then
                cur=$((line - 1))
            fi
        fi
        printf "\n"
        UI_CHOICE_INDEX="${cur}"
        return 0
    fi

    printf "%s  (Use ↑/↓ or 1-%d, then press Enter)%s\n" "${C_DIM}" "${count}" "${C_RESET}"
    local i key rest
    while true; do
        for ((i = 0; i < count; i++)); do
            if [[ "${i}" -eq "${cur}" ]]; then
                printf "\r\033[2K  %s▸ [%d] %s%s\n" "${C_ACCENT}${C_BOLD}" "$((i + 1))" "${options[$i]}" "${C_RESET}"
            else
                printf "\r\033[2K    [%d] %s\n" "$((i + 1))" "${options[$i]}"
            fi
        done

        IFS= read -rsn1 key || break
        if [[ -z "${key}" ]]; then
            break
        elif [[ "${key}" == $'\x1b' ]]; then
            IFS= read -rsn2 -t 0.05 rest || rest=""
            case "${rest}" in
                "[A") cur=$(( (cur - 1 + count) % count )) ;;
                "[B") cur=$(( (cur + 1) % count )) ;;
            esac
        elif [[ "${key}" == "k" || "${key}" == "K" ]]; then
            cur=$(( (cur - 1 + count) % count ))
        elif [[ "${key}" == "j" || "${key}" == "J" ]]; then
            cur=$(( (cur + 1) % count ))
        elif [[ "${key}" =~ ^[1-9]$ ]] && (( key <= count )); then
            cur=$((key - 1))
            printf "\033[%dA" "${count}"
            for ((i = 0; i < count; i++)); do
                if [[ "${i}" -eq "${cur}" ]]; then
                    printf "\r\033[2K  %s▸ [%d] %s%s\n" "${C_ACCENT}${C_BOLD}" "$((i + 1))" "${options[$i]}" "${C_RESET}"
                else
                    printf "\r\033[2K    [%d] %s\n" "$((i + 1))" "${options[$i]}"
                fi
            done
            break
        fi
        printf "\033[%dA" "${count}"
    done
    printf "\n"
    UI_CHOICE_INDEX="${cur}"
}

ui_confirm() {
    local prompt="$1"
    local default_yes="${2:-1}"
    if [[ "${UI_ENGINE}" == "gum" ]]; then
        if [[ "${default_yes}" -eq 1 ]]; then
            gum confirm --default=true "${prompt}"
        else
            gum confirm --default=false "${prompt}"
        fi
        return $?
    fi
    local hint="[Y/n]"
    [[ "${default_yes}" -eq 0 ]] && hint="[y/N]"
    local reply=""
    printf "%s%s%s %s: " "${C_BOLD}" "${prompt}" "${C_RESET}" "${hint}"
    if ! IFS= read -r reply; then
        [[ "${default_yes}" -eq 1 ]]
        return $?
    fi
    reply="${reply,,}"
    reply="${reply//[[:space:]]/}"
    if [[ -z "${reply}" ]]; then
        [[ "${default_yes}" -eq 1 ]]
        return $?
    fi
    [[ "${reply}" == "y" || "${reply}" == "yes" ]]
}

ui_customize_components() {
    local labels=(
        "Notifications & Screen Lock (SwayNC, Hyprlock, Hypridle)"
        "Transient Desktop Panels (Spotlight, Clipboard, Screenshot, Quick Settings)"
        "System Settings & Swap Manager (soopr-settings + pkexec helper)"
        "Soopy Glass App Shop (soopy + Pacman pkexec helper + AppStream)"
        "Catppuccin Cursor Themes"
    )
    local states=("${COMP_NOTIFS_LOCK}" "${COMP_PANELS}" "${COMP_SETTINGS_SWAP}" "${COMP_SOOPY}" "${COMP_CURSORS}")
    local count="${#labels[@]}"

    if [[ "${UI_ENGINE}" == "gum" ]]; then
        local preselected=()
        local i
        for ((i = 0; i < count; i++)); do
            [[ "${states[$i]}" -eq 1 ]] && preselected+=(--selected "${labels[$i]}")
        done
        local chosen=""
        chosen="$(gum choose --no-limit --header "Toggle optional desktop components (Space to toggle, Enter to confirm):" "${preselected[@]}" "${labels[@]}")" || true
        for ((i = 0; i < count; i++)); do
            if grep -Fqx "${labels[$i]}" <<< "${chosen}"; then
                states[$i]=1
            else
                states[$i]=0
            fi
        done
    elif [[ ! -t 0 ]]; then
        printf "%sCustom Components (enter comma-separated numbers to toggle, or Enter to keep defaults):%s\n" "${C_BOLD}" "${C_RESET}"
        local i line=""
        for ((i = 0; i < count; i++)); do
            local box="[ ]"
            [[ "${states[$i]}" -eq 1 ]] && box="[x]"
            printf "  %s %d. %s\n" "${box}" "$((i + 1))" "${labels[$i]}"
        done
        printf "Toggle numbers (or Enter): "
        if IFS= read -r line && [[ -n "${line}" ]]; then
            local tok
            for tok in ${line//,/ }; do
                if [[ "${tok}" =~ ^[1-5]$ ]]; then
                    local idx=$((tok - 1))
                    states[$idx]=$((1 - states[$idx]))
                fi
            done
        fi
        printf "\n"
    else
        printf "%sToggle Custom Components%s %s(↑/↓ move, Space or 1-5 toggle, Enter confirm)%s\n" \
            "${C_BOLD}" "${C_RESET}" "${C_DIM}" "${C_RESET}"
        local cur=0 i key rest
        while true; do
            for ((i = 0; i < count; i++)); do
                local box="[ ]"
                [[ "${states[$i]}" -eq 1 ]] && box="[✓]"
                if [[ "${i}" -eq "${cur}" ]]; then
                    printf "\r\033[2K  %s▸ %s %d. %s%s\n" "${C_ACCENT}${C_BOLD}" "${box}" "$((i + 1))" "${labels[$i]}" "${C_RESET}"
                else
                    printf "\r\033[2K    %s %d. %s\n" "${box}" "$((i + 1))" "${labels[$i]}"
                fi
            done
            IFS= read -rsn1 key || break
            if [[ -z "${key}" ]]; then
                break
            elif [[ "${key}" == " " ]]; then
                states[$cur]=$((1 - states[$cur]))
            elif [[ "${key}" == $'\x1b' ]]; then
                IFS= read -rsn2 -t 0.05 rest || rest=""
                case "${rest}" in
                    "[A") cur=$(( (cur - 1 + count) % count )) ;;
                    "[B") cur=$(( (cur + 1) % count )) ;;
                esac
            elif [[ "${key}" == "k" || "${key}" == "K" ]]; then
                cur=$(( (cur - 1 + count) % count ))
            elif [[ "${key}" == "j" || "${key}" == "J" ]]; then
                cur=$(( (cur + 1) % count ))
            elif [[ "${key}" =~ ^[1-5]$ ]]; then
                local idx=$((key - 1))
                states[$idx]=$((1 - states[$idx]))
            fi
            printf "\033[%dA" "${count}"
        done
        printf "\n"
    fi

    COMP_NOTIFS_LOCK="${states[0]}"
    COMP_PANELS="${states[1]}"
    COMP_SETTINGS_SWAP="${states[2]}"
    COMP_SOOPY="${states[3]}"
    COMP_CURSORS="${states[4]}"
}

# ------------------------------------------------------------------------------
# SHA256 Verification & Pre-Built GitHub Release Resolution
# ------------------------------------------------------------------------------
verify_sha256_checksum() {
    local artifact_file="$1"
    local checksum_file="$2"

    if [[ ! -f "${artifact_file}" || ! -f "${checksum_file}" ]]; then
        log_err "Missing downloaded release artifact or .sha256 checksum file."
        return 1
    fi
    local expected=""
    expected="$(awk '{ if ($1 ~ /^[0-9a-fA-F]{64}$/) { print tolower($1); exit } }' "${checksum_file}")"
    if [[ -z "${expected}" || ! "${expected}" =~ ^[0-9a-f]{64}$ ]]; then
        log_err "Malformed .sha256 file (expected 64-character hex SHA256 digest)."
        return 1
    fi
    local actual=""
    actual="$(sha256sum -- "${artifact_file}" | awk '{ print tolower($1) }')"
    if [[ "${actual}" != "${expected}" ]]; then
        log_err "SHA256 CHECKSUM MISMATCH for $(basename -- "${artifact_file}")!"
        log_err "  Expected : ${expected}"
        log_err "  Actual   : ${actual}"
        return 1
    fi
    return 0
}

# Return codes for fetch_prebuilt_binaries:
#   0 = downloaded, verified SHA256, and extracted cleanly into $1
#   2 = offline or release asset does not exist yet (safe to fall back to cargo source build)
#   1 = security / integrity failure (e.g. SHA256 mismatch or unsafe archive) -> MUST ABORT
fetch_prebuilt_binaries() {
    local out_dir="$1"
    local arch="${SOOPR_TARGET_ARCH:-$(uname -m)}"
    if [[ "${arch}" != "x86_64" ]]; then
        log_warn "Pre-built archive lookup supports x86_64 only (detected ${arch})."
        return 2
    fi
    if ! command -v curl >/dev/null 2>&1 || ! command -v sha256sum >/dev/null 2>&1; then
        log_warn "curl or sha256sum not available for pre-built download."
        return 2
    fi

    local dl_dir
    dl_dir="$(mktemp -d)" || return 2

    local candidates=(
        "soopr-${RELEASE_TAG}-x86_64.tar.zst"
        "soopr-${RELEASE_TAG}-x86_64.tar.gz"
        "soopr-x86_64.tar.zst"
        "soopr-x86_64.tar.gz"
    )
    local asset="" archive_path="" sha_path="" downloaded=0
    for asset in "${candidates[@]}"; do
        if [[ "${asset}" == *.tar.zst ]] && ! command -v zstd >/dev/null 2>&1; then
            continue
        fi
        archive_path="${dl_dir}/${asset}"
        sha_path="${dl_dir}/${asset}.sha256"
        if curl -fsSL --retry 1 --connect-timeout 8 --max-time 120 \
            "${RELEASE_BASE_URL}/${asset}" -o "${archive_path}" 2>/dev/null; then
            downloaded=1
            if ! curl -fsSL --retry 1 --connect-timeout 8 --max-time 30 \
                "${RELEASE_BASE_URL}/${asset}.sha256" -o "${sha_path}" 2>/dev/null; then
                rm -rf -- "${dl_dir}"
                log_err "Downloaded '${asset}' but its mandatory '${asset}.sha256' checksum file was missing!"
                return 1
            fi
            break
        fi
    done

    if [[ "${downloaded}" -eq 0 ]]; then
        rm -rf -- "${dl_dir}"
        return 2
    fi

    log_step "Verifying mandatory SHA256 checksum for ${asset}..."
    if ! verify_sha256_checksum "${archive_path}" "${sha_path}"; then
        rm -rf -- "${dl_dir}"
        return 1
    fi

    local extract_dir="${dl_dir}/extracted"
    mkdir -p -- "${extract_dir}" "${out_dir}"

    # Reject archives containing absolute paths or parent traversal before extraction.
    local list_out=""
    if [[ "${archive_path}" == *.tar.zst ]]; then
        list_out="$(tar --use-compress-program=zstd -tf "${archive_path}")" || { rm -rf -- "${dl_dir}"; return 1; }
    else
        list_out="$(tar -tzf "${archive_path}")" || { rm -rf -- "${dl_dir}"; return 1; }
    fi
    if grep -Eq '(^/|^\.\./|/\.\./|/\.\.$)' <<< "${list_out}"; then
        rm -rf -- "${dl_dir}"
        log_err "Refusing to extract archive with unsafe path traversal entries."
        return 1
    fi

    if [[ "${archive_path}" == *.tar.zst ]]; then
        tar --use-compress-program=zstd -xf "${archive_path}" -C "${extract_dir}" --no-same-owner
    else
        tar -xzf "${archive_path}" -C "${extract_dir}" --no-same-owner
    fi

    local bin found_path
    for bin in sooprwm sooprctl sooprtheme; do
        found_path="$(find "${extract_dir}" -maxdepth 3 -type f -name "${bin}" | head -n 1)"
        if [[ -z "${found_path}" ]]; then
            rm -rf -- "${dl_dir}"
            log_err "Verified release archive did not contain required binary '${bin}'."
            return 1
        fi
        install -Dm755 "${found_path}" "${out_dir}/${bin}"
    done

    rm -rf -- "${dl_dir}"
    return 0
}

# Before pacman runs we can rely on Bash and coreutils, but not Python or GTK.
OFFLINE=0
internet_ready() {
    if command -v curl >/dev/null; then
        curl -fsS --max-time 4 -o /dev/null https://archlinux.org/ 2>/dev/null
    else
        timeout 4 getent ahosts archlinux.org >/dev/null 2>&1
    fi
}

wifi_backend() {
    if command -v nmcli >/dev/null &&
       timeout 3 nmcli -t -f TYPE,STATE device status 2>/dev/null |
           awk -F: '$1=="wifi" && $2!="unmanaged" {found=1} END {exit !found}'; then
        nmcli radio wifi on >/dev/null || return 1
        WIFI_BACKEND=nmcli
        return 0
    fi
    command -v iwctl >/dev/null || return 1
    WIFI_DEVICE=$(timeout 3 iwctl station list 2>/dev/null |
        sed -E 's/\x1B\[[0-9;]*[a-zA-Z]//g' |
        awk '$2 ~ /^(connected|connecting|disconnected|roaming)$/ && !dev {dev=$1} END {print dev}') || return 1
    WIFI_BACKEND=iwctl
    [[ -n "$WIFI_DEVICE" ]]
}

wifi_scan() {
    if [[ "$WIFI_BACKEND" == nmcli ]]; then
        timeout 5 nmcli device wifi rescan
    else
        # iwd returns before the radio finishes scanning.
        local status
        status=$(timeout 2 iwctl station "$WIFI_DEVICE" show) || return 1
        if ! grep -Eq 'Scanning[[:space:]]+yes' <<< "$status"; then
            timeout 5 iwctl station "$WIFI_DEVICE" scan
        fi
    fi
}

wifi_names() {
    if [[ "$WIFI_BACKEND" == nmcli ]]; then
        # A single unescaped column preserves spaces, backslashes and colons.
        timeout 2 nmcli -t -e no -f SSID device wifi list --rescan no
    else
        timeout 2 iwctl station "$WIFI_DEVICE" get-networks rssi-dbms |
            sed -nE 's/\x1B\[[0-9;]*[a-zA-Z]//g; s/^[[:space:]]*>?[[:space:]]*//;
                s/[[:space:]]+(open|psk|sae|owe|wep|8021x)[[:space:]]+(-?[0-9]+|\*+)[[:space:]]*$//p'
    fi
}

wifi_picker() (
    export LC_ALL=C.UTF-8 NO_COLOR=1
    local WIFI_BACKEND WIFI_DEVICE scan_pid="" next_scan=0 choice="" key index rc
    local -a names=()
    wifi_backend || { log_warn "No managed Wi-Fi adapter found with nmcli or iwctl."; return 1; }
    trap 'if [[ -n "$scan_pid" ]]; then wait "$scan_pid" || true; fi' EXIT
    while true; do
        if (( SECONDS >= next_scan )) && { [[ -z "$scan_pid" ]] || ! kill -0 "$scan_pid" 2>/dev/null; }; then
            wifi_scan </dev/null >/dev/null 2>&1 &
            scan_pid=$!
            next_scan=$((SECONDS + 3))
        fi
        # Freeze the numbering while a multi-digit selection is being entered.
        if [[ -z "$choice" ]]; then
            mapfile -t names < <(wifi_names 2>/dev/null | awk 'length && !seen[$0]++')
        fi
        if [[ -t 1 ]]; then printf '\033[2J\033[H'; fi
        printf 'Nearby Wi-Fi networks (%s)\n' "$WIFI_BACKEND"
        for index in "${!names[@]}"; do
            printf '  %2d  %s\n' "$((index + 1))" "${names[index]//[[:cntrl:]]/?}"
        done
        if (( ! ${#names[@]} )); then printf '  Scanning…\n'; fi
        printf 'Select a number and press Enter, or q to continue offline > %s' "$choice"
        if IFS= read -rsn1 -t 1 key; then
            case "$key" in
                q|Q) printf '\n'; return 1 ;;
                [0-9]) if (( ${#choice} < 4 )); then choice+="$key"; fi ;;
                $'\177'|$'\b') choice=${choice%?} ;;
                '') index=$((10#${choice:-0} - 1))
                    if (( index >= 0 && index < ${#names[@]} )); then break; fi
                    choice="" ;;
            esac
        else
            rc=$?
            if (( rc <= 128 )); then return 1; fi  # EOF, not a timeout
        fi
    done
    printf '\nConnecting to %q. Password input is hidden.\n' "${names[index]}"
    if [[ -n "$scan_pid" ]]; then wait "$scan_pid" || true; scan_pid=""; fi
    # Delegate the masked prompt to the backend. No secrets in argv, logs or files.
    if [[ "$WIFI_BACKEND" == nmcli ]]; then
        nmcli --ask device wifi connect "${names[index]}" || return 2
    else
        iwctl station "$WIFI_DEVICE" connect "${names[index]}" || return 2
    fi
    for _ in {1..5}; do
        if internet_ready; then return 0; fi
        sleep 1
    done
    return 2
)

prepare_internet() {
    if (( ! USE_TUI || DRY_RUN || SKIP_DEPS )) || [[ -n "$DESTDIR" ]] || internet_ready; then return 0; fi
    log_warn "No internet connection detected."
    while ui_confirm "Connect to Wi-Fi now?" 1; do
        if wifi_picker; then
            log_step "Internet access verified."
            return 0
        elif [[ $? -eq 1 ]]; then
            break
        fi
        log_warn "Internet access could not be verified. Try another network or continue offline."
    done
    OFFLINE=1
    log_warn "Continuing offline. Skipping online extras. Required packages must be installed or cached."
}

setup_network_dns() {
    local config=$1 resolv=${2:-/etc/resolv.conf} nm_dns=${3:-/run/NetworkManager/resolv.conf}
    local target resolved=0
    local -a elevate=()
    if (( EUID != 0 )); then elevate=(sudo); fi
    target=$(readlink -m -- "$resolv") || return 1
    # Respect custom DNS managers and static resolver files. Repair a managed
    # stub even if its symlink currently dangles because resolved is stopped.
    if [[ "$target" == /run/systemd/resolve/* ]] ||
       grep -Eq '^[[:space:]]*nameserver[[:space:]]+127\.0\.0\.5[34]([[:space:]]|$)' "$resolv" 2>/dev/null ||
       grep -Eq '^[[:space:]]*dns[[:space:]]*=[[:space:]]*systemd-resolved' <<< "$config"; then
        resolved=1
        if ! systemctl is-active --quiet systemd-resolved.service ||
           ! systemctl is-enabled --quiet systemd-resolved.service; then
            run_cmd "${elevate[@]}" systemctl enable --now systemd-resolved.service || return 1
            run_cmd "${elevate[@]}" nmcli general reload dns-full || return 1
        fi
    fi
    if grep -Eq '^[[:space:]]*nameserver[[:space:]]+[^[:space:]#]' "$resolv" 2>/dev/null; then
        return 0
    fi
    if grep -Eq '^[[:space:]]*(dns[[:space:]]*=[[:space:]]*none|rc-manager[[:space:]]*=[[:space:]]*unmanaged)' <<< "$config" ||
       [[ -L "$resolv" && "$target" != /run/systemd/resolve/* && "$target" != "$nm_dns" ]] ||
       { [[ ! -L "$resolv" && -s "$resolv" ]] && ! grep -q '^# Generated by NetworkManager' "$resolv" 2>/dev/null; }; then
        log_warn "No nameserver in $resolv. Preserving custom DNS configuration."
        return 0
    fi
    run_cmd "${elevate[@]}" nmcli general reload dns-full || return 1
    if (( resolved )); then nm_dns=/run/systemd/resolve/stub-resolv.conf; fi
    grep -Eq '^[[:space:]]*nameserver[[:space:]]+[^[:space:]#]' "$nm_dns" || return 1
    if [[ "$target" != "$nm_dns" ]]; then
        run_cmd "${elevate[@]}" ln -sfnT -- "$nm_dns" "$resolv" || return 1
    fi
}

setup_networkmanager() {
    if (( SKIP_DEPS || ! COMP_PANELS )) || [[ -n "$DESTDIR" ]]; then return 0; fi
    local -a admin=()
    if (( EUID != 0 )); then admin=(sudo); fi
    run_cmd "${admin[@]}" systemctl enable --now NetworkManager.service || return 1
    if (( DRY_RUN )); then
        log_step "Would check /etc/resolv.conf, NetworkManager DNS and systemd-resolved.service."
        log_step "Would check NetworkManager readiness and disable conflicting standalone iwd.service."
        return 0
    fi
    systemctl is-active --quiet NetworkManager.service || return 1
    local config devices stations
    config=$("${admin[@]}" NetworkManager --print-config) || return 1
    setup_network_dns "$config" || log_warn "Could not restore DNS. Check NetworkManager and /etc/resolv.conf."
    devices=$(LC_ALL=C nmcli -t -f DEVICE,TYPE,STATE device status) || return 1
    if ! systemctl is-enabled --quiet iwd.service && ! systemctl is-active --quiet iwd.service; then
        return 0
    fi
    # Never stop NetworkManager's own iwd backend or take an unmanaged adapter offline.
    if grep -Eq '^[[:space:]]*wifi\.backend[[:space:]]*=[[:space:]]*iwd' <<< "$config"; then return 0; fi
    if grep -Eq '(^|:)wifi:unmanaged' <<< "$devices" ||
       ! grep -Eq '(^|:)wifi:(connected|disconnected|connecting)' <<< "$devices"; then
        log_warn "NetworkManager has no ready Wi-Fi adapter. Leaving iwd unchanged."
        return 0
    fi
    if systemctl is-active --quiet iwd.service; then
        stations=$(LC_ALL=C NO_COLOR=1 timeout 3 iwctl station list) || return 1
        # Preserve a live standalone link unless NM already owns the same station.
        local station state
        while read -r station state _; do
            case "$state" in
                connected|connecting|roaming)
                    if ! grep -Fxq -- "$station:wifi:connected" <<< "$devices"; then
                        log_warn "Preserving the live iwd connection until reboot. NetworkManager will start on next boot."
                        run_cmd "${admin[@]}" systemctl disable iwd.service
                        return
                    fi
                    ;;
            esac
        done <<< "$stations"
    fi
    run_cmd "${admin[@]}" systemctl disable --now iwd.service
}

install_packages() {
    log_step "Installing Arch Linux runtime & desktop dependencies (${PROFILE} profile)..."
    local -a PACMAN=(pacman)
    if [[ "${EUID}" -ne 0 ]]; then
        PACMAN=(sudo pacman)
    fi
    run_cmd "${PACMAN[@]}" -S --needed --noconfirm "${ARCH_PACKAGES[@]}"
    if (( ! OFFLINE && COMP_SOOPY )); then
        run_cmd "${PACMAN[@]}" -S --needed --noconfirm archlinux-appstream-data ||
            log_warn "Optional AppStream catalog unavailable. Soopy will use pacman."
    fi
    if (( ! OFFLINE && ! DRY_RUN )) && ! pacman -Qq polkit-gnome >/dev/null 2>&1; then
        "${PACMAN[@]}" -S --needed --noconfirm polkit-gnome ||
            log_warn "optional polkit-gnome agent unavailable."
    fi
}

run_as_target_user() {
    if [[ "${DRY_RUN}" -eq 1 ]]; then
        printf "  %s[dry-run]%s" "${C_DIM}" "${C_RESET}"
        printf " %q" "$@"
        printf "\n"
        return 0
    fi
    if [[ "${EUID}" -eq 0 && -n "${SUDO_USER:-}" && "${SUDO_USER}" != "root" ]]; then
        sudo -u "${SUDO_USER}" -H "$@"
    else
        "$@"
    fi
}

setup_kitty() {
    log_step "Setting up Fish autosuggestions for default Kitty profiles..."
    run_as_target_user bash -s -- "$SHARE_DIR/defaults" <<'KITTY'
set -eu
config="${XDG_CONFIG_HOME:-$HOME/.config}"
for rel in fastfetch/config.jsonc fish/conf.d/soopr.fish; do
    if [[ ! -e "$config/$rel" && ! -L "$config/$rel" ]]; then
        install -Dm644 "$1/$rel" "$config/$rel"
    fi
done
shell=$(command -v fish) || exit 0
dir="$config/kitty"
mkdir -p "$dir"
# Seed only missing files. Explicit Kitty shell preferences and shell startup files stay intact.
if [[ ! -e "$dir/kitty.conf" && ! -L "$dir/kitty.conf" ]]; then
    if [[ -x /usr/bin/fish ]]; then
        cp -n -- "$1/kitty/kitty.conf" "$dir/kitty.conf"
    else
        sed '/^shell \/usr\/bin\/fish$/d' "$1/kitty/kitty.conf" > "$dir/kitty.conf"
    fi
fi
if grep -Fxq 'globinclude soopr-shell*.conf' "$dir/kitty.conf" &&
   [[ ! -e "$dir/soopr-shell.conf" && ! -L "$dir/soopr-shell.conf" ]]; then
    printf 'shell %s\n' "$shell" > "$dir/soopr-shell.conf"
fi
KITTY
}

# Retire only the profile blocks written by older soopr installers.
remove_legacy_login_hooks() {
    run_as_target_user python3 - <<'HOOKS'
import os
from pathlib import Path

home = Path.home()
config = Path(os.environ.get("XDG_CONFIG_HOME") or home / ".config")
for path in (home / ".bash_profile", config / "fish/conf.d/soopr-autostart.fish"):
    if not path.is_file() or path.is_symlink():
        continue
    before, marker, rest = path.read_bytes().partition(b"\n# >>> soopr tty1 >>>\n")
    block, stop, after = rest.partition(b"\n# <<< soopr tty1 <<<\n")
    if marker and stop and b"exec start-soopr" in block:
        if before or after:
            path.write_bytes(before + after)
        else:
            path.unlink()
HOOKS
}

# Change the next boot only. Never stop the service hosting this installer.
setup_greeter() {
    local opacity=0.55
    local -a managers=(sddm.service gdm.service lightdm.service ly.service ly@tty1.service lxdm.service lemurs.service)
    if (( DRY_RUN )); then
        log_step "[dry-run] $DESTDIR/etc/soopr/greeter.toml preset=$PRESET surface_opacity=$opacity wallpaper=$PREFIX/share/soopr/wallpapers/soopr-cyan-current-4k.png"
        log_step "[dry-run] $DESTDIR/etc/greetd/config.toml vt = 1, user = greeter, command = $PREFIX/bin/soopr-greeter-session"
        log_step "[dry-run] Back up changed login files as .bak.*"
        if [[ -z $DESTDIR ]]; then
            log_step "[dry-run] Ensure system user greeter can run sooprwm --greeter and read the theme and wallpaper"
            log_step "[dry-run] Disable enabled conflicts before switching login (${managers[*]})"
            log_step "[dry-run] Remove legacy soopr login hooks and managed getty override if present"
            log_step "[dry-run] systemctl enable greetd.service for next boot (use graphical.target if booting to multi-user.target)"
        fi
        return 0
    fi

    "${SUDO[@]}" bash -seu -- "$DESTDIR" "$USE_SYSTEMD" "$PREFIX" "$PRESET" "$opacity" "${SUDO_UID:-$UID}" "${managers[@]}" <<'SETUP'
root=$1 live=$2 prefix=$3 preset=$4 opacity=$5 publisher=$6
shift 6
config=$root/etc/greetd/config.toml
theme=$root/etc/soopr/greeter.toml
wallpaper=$prefix/share/soopr/wallpapers/soopr-cyan-current-4k.png
if (( live )); then
    systemctl cat greetd.service >/dev/null
    if ! id greeter >/dev/null 2>&1; then
        useradd --system --user-group --create-home --home-dir /var/lib/greeter --shell /usr/bin/nologin greeter
    fi
    # An active PAM/logind seat grants DRM and input access for the session only.
    uid=$(id -u greeter)
    (( uid > 0 && uid < 1000 )) || { echo "Expected a system account for greeter" >&2; exit 1; }
    runuser -u greeter -- test -x "$prefix/bin/soopr-greeter-session"
    runuser -u greeter -- test -x "$prefix/bin/soopr-greeter"
    runuser -u greeter -- "$prefix/bin/sooprwm" --help | grep -q -- '--greeter' || {
        echo "Installed sooprwm lacks --greeter. Rebuild with --source." >&2
        exit 1
    }
    runuser -u greeter -- test -r "$wallpaper"
fi

install -d -m755 "$root/etc/soopr"
mkdir -p -m755 "$root/etc/greetd"
tmp=$(mktemp -d)
stamp=$(date +%s%N)
changed=()
disabled=()
undo_enable=0

# Only undo changes made by this invocation, including on a failed upgrade.
finish() {
    local status=$? file unit
    set +e
    if (( status != 0 )); then
        echo "Greeter setup failed. Restoring previous login configuration." >&2
        if (( undo_enable )); then systemctl disable greetd.service; fi
        for file in "${changed[@]}"; do
            if [[ -e $file.bak.$stamp || -L $file.bak.$stamp ]]; then
                cp -aT --remove-destination "$file.bak.$stamp" "$file"
            else
                rm -f -- "$file"
            fi
        done
        for unit in "${disabled[@]}"; do systemctl enable "$unit"; done
    fi
    rm -rf -- "$tmp"
    exit "$status"
}
trap finish EXIT
cat > "$tmp/greeter.toml" <<THEME
# Managed by soopr-greeter
wallpaper = "$wallpaper"
[theme]
preset = "$preset"
surface_opacity = $opacity
THEME
cat > "$tmp/config.toml" <<GREETD
# Managed by soopr-greeter
[terminal]
vt = 1
[default_session]
command = "$prefix/bin/soopr-greeter-session"
user = "greeter"
GREETD
for file in "$theme" "$config"; do
    source_file=$tmp/${file##*/}
    if [[ -L $file || ! -f $file ]] || ! cmp -s "$source_file" "$file"; then
        if [[ -f $file || -L $file ]]; then cp -a -- "$file" "$file.bak.$stamp"; fi
        changed+=("$file")
    fi
    install -CTm644 "$source_file" "$file"
done

if (( live )); then
    runuser -u greeter -- test -r "$theme"
    # Provision once. Upgrading as a different user never transfers consent.
    owner=/etc/soopr/signin-owner
    cache=/var/lib/soopr-signin
    if [[ -z $root && $publisher =~ ^[0-9]+$ && ! -e $owner && ! -L $owner && ! -e $cache && ! -L $cache ]] &&
       (( publisher >= 1000 && publisher < 60000 )); then
        mkdir -m700 "$cache"
        chmod 2700 "$cache"
        setfacl -m "u:$publisher:rwx,u:greeter:r-x,d:u::rw-,d:u:greeter:r--,d:g::---,d:o::---" "$cache"
        printf '%s\n' "$publisher" | install -m644 /dev/stdin "$owner"
    fi
    target=$(systemctl get-default)
    previous=$(systemctl is-enabled greetd.service 2>/dev/null || true)
    for unit in "$@"; do
        if [[ $(systemctl is-enabled "$unit" 2>/dev/null) == enabled ]]; then
            echo "Replacing enabled $unit with greetd.service (soopr-greeter) on next boot."
            disabled+=("$unit")
            systemctl disable "$unit"
        fi
    done
    # Enabling greetd reloads the unit files, including changes to the old override.
    dropin=$root/etc/systemd/system/getty@tty1.service.d/soopr-autologin.conf
    if [[ -f $dropin && ! -L $dropin ]] && grep -q '^# Managed by soopr for ' "$dropin"; then
        mv -- "$dropin" "$dropin.bak.$stamp"
        changed+=("$dropin")
    fi
    if [[ $previous != enabled ]]; then undo_enable=1; fi
    systemctl enable greetd.service
    if [[ $target == multi-user.target ]]; then
        systemctl set-default graphical.target
    fi
fi
SETUP
    if (( USE_SYSTEMD )); then
        remove_legacy_login_hooks || log_warn "Could not remove legacy soopr shell hooks."
        log_step "soopr-greeter is enabled via greetd on VT1 for the next boot."
    elif [[ -n $DESTDIR ]]; then
        log_step "Staged soopr-greeter configuration under $DESTDIR without changing host accounts or services."
    else
        log_warn "No running systemd detected. Installed soopr-greeter files only. Rerun on the booted system to provision the account and enable greetd."
    fi
}

# Preview the normal systemd plan even on a headless build host.
USE_SYSTEMD=0
if [[ -z $DESTDIR ]] && { (( DRY_RUN )) || [[ -d /run/systemd/system ]]; }; then
    USE_SYSTEMD=1
fi

# Run Hardware Detection & Optional --detect-hardware Short-Circuit
# ------------------------------------------------------------------------------
detect_hardware

if [[ "${DETECT_ONLY}" -eq 1 ]]; then
    print_hardware_card
    exit 0
fi

# ------------------------------------------------------------------------------
# Interactive 3-Step TUI Flow
# ------------------------------------------------------------------------------
USE_TUI=0
if [[ "${FORCE_INTERACTIVE}" == "1" && "${NON_INTERACTIVE}" -eq 0 ]]; then
    USE_TUI=1
elif [[ "${NON_INTERACTIVE}" -eq 0 && -z "${DESTDIR}" && -t 0 && -t 1 ]]; then
    USE_TUI=1
fi

if [[ "${USE_TUI}" -eq 1 ]]; then
    # STEP 1: Welcome & Hardware Preview
    printf "%s[Step 1/3]%s Welcome & Hardware Preview (UI engine: %s)\n" "${C_ACCENT}${C_BOLD}" "${C_RESET}" "${UI_ENGINE}"
    print_hardware_card

    # STEP 2: Profile & Binary Source Selection
    printf "%s[Step 2/3]%s Installation Profile & Binary Source\n\n" "${C_ACCENT}${C_BOLD}" "${C_RESET}"
    default_prof_idx=0
    case "${PROFILE}" in
        recommended) default_prof_idx=0 ;;
        minimal) default_prof_idx=1 ;;
        custom) default_prof_idx=2 ;;
    esac
    ui_choose "Choose your soopr desktop profile:" "${default_prof_idx}" \
        "Recommended — Full desktop (Waybar, SwayNC, Spotlight, Clipboard, Settings, Soopy)" \
        "Minimal     — Core compositor + essential session, Waybar & Kitty terminal only" \
        "Custom      — Toggle optional components & pick default theme preset"
    case "${UI_CHOICE_INDEX}" in
        0) PROFILE="recommended"; apply_profile_flags "recommended" ;;
        1) PROFILE="minimal"; apply_profile_flags "minimal" ;;
        2)
            PROFILE="custom"
            ui_customize_components
            ;;
    esac

    if [[ "${PROFILE}" == "custom" || "${PRESET_EXPLICIT}" -eq 0 ]]; then
        default_preset_idx=0
        case "${PRESET}" in
            dark) default_preset_idx=0 ;;
            light) default_preset_idx=1 ;;
            catppuccin-mocha) default_preset_idx=2 ;;
            catppuccin-latte) default_preset_idx=3 ;;
        esac
        ui_choose "Choose default perceptual theme preset:" "${default_preset_idx}" \
            "Dark              (Oklab Obsidian Glass)" \
            "Light             (Oklab Daylight Frost)" \
            "Catppuccin Mocha  (Warm Pastel Dark Glass)" \
            "Catppuccin Latte  (Warm Pastel Light Frost)"
        case "${UI_CHOICE_INDEX}" in
            0) PRESET="dark" ;;
            1) PRESET="light" ;;
            2) PRESET="catppuccin-mocha" ;;
            3) PRESET="catppuccin-latte" ;;
        esac
    fi

    if [[ "${SKIP_BUILD}" -eq 0 ]]; then
        default_src_idx=0
        if [[ "${BINARY_SOURCE}" == "source" ]] || command -v cargo >/dev/null 2>&1; then
            [[ "${BINARY_SOURCE}" != "prebuilt" ]] && default_src_idx=1
        fi
        ui_choose "Choose core binary source (sooprwm, sooprctl, sooprtheme):" "${default_src_idx}" \
            "Pre-built Release Binary (GitHub Releases ${RELEASE_TAG} + SHA256 check, source fallback)" \
            "Build from Source        (Local cargo build --release)"
        case "${UI_CHOICE_INDEX}" in
            0) BINARY_SOURCE="prebuilt" ;;
            1) BINARY_SOURCE="source" ;;
        esac
    fi

    if [[ "${UPDATE_CONFIGS}" -eq 0 && "${BOOTSTRAP_USER}" -eq 0 ]]; then
        ui_choose "User configuration handling (~/.config/soopr/):" 0 \
            "Seed missing user configs (safe, preserves all existing files)" \
            "Refresh managed defaults with timestamped .bak backups (--update-configs)" \
            "Skip user config bootstrap"
        case "${UI_CHOICE_INDEX}" in
            0) BOOTSTRAP_USER=1; UPDATE_CONFIGS=0 ;;
            1) UPDATE_CONFIGS=1; BOOTSTRAP_USER=0 ;;
            2) BOOTSTRAP_USER=0; UPDATE_CONFIGS=0 ;;
        esac
    fi
else
    if [[ "${BINARY_SOURCE}" == "auto" ]]; then
        BINARY_SOURCE="source"
    fi
fi

# ------------------------------------------------------------------------------
# Package Lists Computed from Profile / Component Selection
# ------------------------------------------------------------------------------
BIN_DIR="${DESTDIR}${PREFIX}/bin"
SHARE_DIR="${DESTDIR}${PREFIX}/share/soopr"
APPS_DIR="${DESTDIR}${PREFIX}/share/applications"
LIB_SOOPR_DIR="${DESTDIR}/usr/lib/soopr"
POLKIT_DIR="${DESTDIR}/usr/share/polkit-1/actions"
SESSIONS_DIR="${DESTDIR}/usr/share/wayland-sessions"

[[ $PREFIX =~ ^/[a-zA-Z0-9_./-]+$ ]] || { log_err "Invalid prefix for greetd"; exit 1; }

ARCH_PACKAGES=(
    greetd
    acl
    xorg-xinit
    brightnessctl
    wireplumber
    pipewire-pulse
    libpulse
    mesa
    libinput
    libxkbcommon
    libdisplay-info
    seatd
    wayland
    xorg-xwayland
    waybar
    upower
    procps-ng
    fuzzel
    xdg-desktop-portal-gtk
    libnotify
    ffmpeg
    xdg-utils
    udisks2
    kitty
    awww
    curl
    unzip
    zstd
    sudo
    python-gobject
    cairo
    pango
    python-cairo
    gtk4
    gtk4-layer-shell
    python-pam
    hyprlock
    gdk-pixbuf2
    librsvg
    webp-pixbuf-loader
    polkit
    inter-font
    ttf-jetbrains-mono-nerd
)

if [[ "${COMP_NOTIFS_LOCK}" -eq 1 ]]; then
    ARCH_PACKAGES+=(swaync hypridle)
fi
if (( COMP_PANELS || COMP_SETTINGS_SWAP )); then
    ARCH_PACKAGES+=(pipewire)
    ARCH_PACKAGES+=(networkmanager wpa_supplicant dnsmasq iwd iw hostapd nftables iproute2 bluez-utils)
fi
if [[ "${COMP_PANELS}" -eq 1 ]]; then
    ARCH_PACKAGES+=(
        pacman-contrib
        fakeroot
        grim
        slurp
        playerctl
        wl-clipboard
        cliphist
        python-pillow
    )
fi
if [[ "${COMP_SETTINGS_SWAP}" -eq 1 ]]; then
    ARCH_PACKAGES+=(zram-generator util-linux e2fsprogs btrfs-progs)
fi
if [[ "${PROFILE}" == recommended ]]; then
    ARCH_PACKAGES+=(7zip fish fastfetch wf-recorder)
fi

CONFIG_POLICY_LABEL="unchanged"
if [[ "${UPDATE_CONFIGS}" -eq 1 ]]; then
    CONFIG_POLICY_LABEL="refresh defaults with timestamped .bak backups (--update-configs)"
elif [[ "${BOOTSTRAP_USER}" -eq 1 ]]; then
    CONFIG_POLICY_LABEL="seed missing configs only (sooprctl init)"
fi

BUILD_POLICY_LABEL="${BINARY_SOURCE}"
[[ "${SKIP_BUILD}" -eq 1 ]] && BUILD_POLICY_LABEL="skip-build (existing target/release)"

# ------------------------------------------------------------------------------
# STEP 3: Review & Install Summary
# ------------------------------------------------------------------------------
if [[ "${USE_TUI}" -eq 1 || "${DRY_RUN}" -eq 1 ]]; then
    if [[ "${USE_TUI}" -eq 1 ]]; then
        printf "%s[Step 3/3]%s Review & Install\n" "${C_ACCENT}${C_BOLD}" "${C_RESET}"
    else
        print_hardware_card
    fi
    printf "  %sProfile%s        : %s (preset: %s)\n" "${C_BOLD}" "${C_RESET}" "${PROFILE}" "${PRESET}"
    printf "  %sBinary Source%s  : %s\n" "${C_BOLD}" "${C_RESET}" "${BUILD_POLICY_LABEL}"
    printf "  %sTarget Prefix%s  : %s ( share: %s )\n" "${C_BOLD}" "${C_RESET}" "${BIN_DIR}" "${SHARE_DIR}"
    printf "  %sPolkit Helpers%s : %s ( policies: %s )\n" "${C_BOLD}" "${C_RESET}" "${LIB_SOOPR_DIR}" "${POLKIT_DIR}"
    printf "  %sSession Entry%s  : %s/soopr.desktop\n" "${C_BOLD}" "${C_RESET}" "${SESSIONS_DIR}"
    if (( USE_SYSTEMD )); then
        printf '  Login          : soopr-greeter via greetd on VT1 (replaces enabled display managers at next boot)\n'
    else
        printf '  Login          : installing soopr-greeter and greetd configuration files only\n'
    fi
    printf "  %sUser Configs%s   : %s\n" "${C_BOLD}" "${C_RESET}" "${CONFIG_POLICY_LABEL}"
    if [[ "${DRY_RUN}" -eq 1 ]]; then
        printf "  %sExecution Mode%s : %sDRY RUN (no system files or packages will be modified)%s\n" \
            "${C_BOLD}" "${C_RESET}" "${C_YELLOW}${C_BOLD}" "${C_RESET}"
    fi
    printf "\n"

    if [[ "${USE_TUI}" -eq 1 ]]; then
        confirm_msg="Proceed with soopr v${VERSION} installation?"
        [[ "${DRY_RUN}" -eq 1 ]] && confirm_msg="Proceed with dry-run simulation?"
        if ! ui_confirm "${confirm_msg}" 1; then
            echo "Installation cancelled by user."
            exit 0
        fi
        printf "\n"
    fi
fi

# ------------------------------------------------------------------------------
# 1. Install Arch Linux Runtime & Desktop Dependencies
# ------------------------------------------------------------------------------
if [[ "${SKIP_DEPS}" -eq 0 && -z "${DESTDIR}" ]]; then
    prepare_internet
    if command -v pacman >/dev/null 2>&1 || (( DRY_RUN )); then
        install_packages
    else
        log_warn "pacman not found; skipping Arch package installation."
    fi
fi

# ------------------------------------------------------------------------------
# 2. Resolve Core Binaries (Pre-Built Verified Release vs. Source Cargo Build)
# ------------------------------------------------------------------------------
PREBUILT_READY=1
for bin in sooprwm sooprctl sooprtheme; do
    if [[ ! -x "${REPO_ROOT}/target/release/${bin}" ]]; then
        PREBUILT_READY=0
        break
    fi
done

BIN_SOURCE_DIR="${REPO_ROOT}/target/release"

ensure_cargo_or_build() {
    if command -v cargo >/dev/null 2>&1; then
        log_step "Building release workspace binaries (sooprwm, sooprctl, sooprtheme)..."
        run_cmd cargo build --release --workspace --manifest-path "${REPO_ROOT}/Cargo.toml" --target-dir "${REPO_ROOT}/target"
        return 0
    fi

    if [[ "${USE_TUI}" -eq 1 && "${SKIP_DEPS}" -eq 0 && -z "${DESTDIR}" ]] && command -v pacman >/dev/null 2>&1; then
        if ui_confirm "cargo was not found. Install 'rust' and 'base-devel' via pacman now?" 1; then
            local pacman_cmd=(pacman)
            [[ "${EUID}" -ne 0 ]] && pacman_cmd=(sudo pacman)
            run_cmd "${pacman_cmd[@]}" -S --needed --noconfirm rust base-devel
            if [[ "${DRY_RUN}" -eq 1 ]] || command -v cargo >/dev/null 2>&1; then
                log_step "Building release workspace binaries (sooprwm, sooprctl, sooprtheme)..."
                run_cmd cargo build --release --workspace --manifest-path "${REPO_ROOT}/Cargo.toml" --target-dir "${REPO_ROOT}/target"
                return 0
            fi
        fi
    fi

    if [[ "${PREBUILT_READY}" -eq 1 ]]; then
        log_step "cargo not installed; using pre-built binaries in target/release/..."
        return 0
    fi

    if [[ "${DRY_RUN}" -eq 1 ]]; then
        log_warn "cargo is not installed (dry-run: would require 'sudo pacman -S --needed rust base-devel')."
        return 0
    fi

    log_err "cargo is not installed and pre-built binaries were not found in target/release/."
    echo "            Install Rust ('sudo pacman -S --needed rust base-devel') or run './install.sh --prebuilt'." >&2
    exit 1
}

if (( OFFLINE )); then
    export CARGO_NET_OFFLINE=true
    if [[ "$BINARY_SOURCE" == prebuilt ]]; then
        BINARY_SOURCE=source
        if (( PREBUILT_READY )); then SKIP_BUILD=1; fi
    fi
fi
if [[ "${SKIP_BUILD}" -eq 0 ]]; then
    if [[ "${BINARY_SOURCE}" == "prebuilt" ]]; then
        if [[ "${DRY_RUN}" -eq 1 ]]; then
            log_step "Look for a pre-built ${RELEASE_TAG} archive at ${RELEASE_BASE_URL}"
            log_step "[dry-run] Require a matching SHA256 checksum for any download. Build locally if no archive is available."
        else
            TMP_STAGING="$(mktemp -d)"
            log_step "Checking pre-built release binaries (${RELEASE_TAG}) from ${RELEASE_BASE_URL}..."
            rc=0
            fetch_prebuilt_binaries "${TMP_STAGING}/bin" || rc=$?
            if [[ "${rc}" -eq 0 ]]; then
                BIN_SOURCE_DIR="${TMP_STAGING}/bin"
                log_step "Verified SHA256 and staged pre-built binaries cleanly."
            elif [[ "${rc}" -eq 2 ]]; then
                log_warn "Pre-built release asset not available or offline; falling back to local build..."
                ensure_cargo_or_build
            else
                exit 1
            fi
        fi
    else
        ensure_cargo_or_build
    fi
fi

# Check the entire set before replacing any binary. ldd can exit successfully
# even when a SONAME or a symbol is missing. Use the normal system search path
# that will be available at login, independent of the builder's environment.
check_core_runtime() {
    local directory="$1" bin file report
    if ! command -v ldd >/dev/null; then
        log_err "Cannot verify runtime libraries without ldd (glibc)."
        return 1
    fi
    for bin in sooprwm sooprctl sooprtheme; do
        file="$directory/$bin"
        if [[ ! -f "$file" || ! -x "$file" ]]; then
            log_err "missing release binary '$file'"
            return 1
        fi
        if ! report=$(env -u LD_LIBRARY_PATH -u LD_PRELOAD -u LD_AUDIT LC_ALL=C ldd -r -- "$file" 2>&1) ||
           grep -Eq 'not found|undefined symbol:|symbol lookup error:' <<< "$report"; then
            log_err "Runtime dependency check failed for $file"
            grep -E 'not found|undefined symbol:|symbol lookup error:' <<< "$report" >&2 ||
                printf '%s\n' "$report" >&2
            log_err "Check system library versions and rebuild from source on the target system. Avoid --skip-build and incompatible prebuilt archives."
            return 1
        fi
        if ! report=$(timeout 5 "$file" --version) || [[ $report != "$bin $VERSION" ]]; then
            log_err "Version mismatch for $file. Expected $bin $VERSION. Rebuild all components."
            return 1
        fi
    done
}

if (( ! DRY_RUN )); then
    log_step "Checking runtime libraries in $BIN_SOURCE_DIR before installation..."
    check_core_runtime "$BIN_SOURCE_DIR"
fi

# ------------------------------------------------------------------------------
# 3. Install Binaries, Transient Glass Panels, Soopy & Polkit Helpers
# ------------------------------------------------------------------------------
SUDO=()
if [[ -z "${DESTDIR}" && "${EUID}" -ne 0 && "${DRY_RUN}" -eq 0 ]]; then
    if [[ ! -w "$(dirname "${BIN_DIR}")" || ! -w "$(dirname "${SHARE_DIR}")" || ! -w "/usr/share" || ! -w "/usr/lib" ]]; then
        SUDO=(sudo)
    fi
fi

log_step "Installing core binaries to ${BIN_DIR}..."
run_cmd "${SUDO[@]}" install -d "${BIN_DIR}"
for bin in sooprwm sooprctl sooprtheme; do
    run_cmd "${SUDO[@]}" install -Dm755 "${BIN_SOURCE_DIR}/${bin}" "${BIN_DIR}/${bin}"
done
if (( ! DRY_RUN )); then
    check_core_runtime "$BIN_DIR"
fi
run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/start-soopr" "${BIN_DIR}/start-soopr"
run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/soopr-panel" "${BIN_DIR}/soopr-panel"
run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr_panel.py" "${BIN_DIR}/soopr_panel.py"
run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr_notifications.py" "${BIN_DIR}/soopr_notifications.py"
run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr_shortcuts.py" "${BIN_DIR}/soopr_shortcuts.py"
run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr_ui.py" "${BIN_DIR}/soopr_ui.py"
run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr_equalizer.py" "${BIN_DIR}/soopr_equalizer.py"
run_cmd "${SUDO[@]}" install -Dm644 "$REPO_ROOT/packaging/soopr-lock.pam" "$DESTDIR/etc/pam.d/soopr-lock"
for tool in soopr-greeter soopr-greeter-session soopr-lock; do
    run_cmd "${SUDO[@]}" install -Dm755 "$REPO_ROOT/packaging/$tool" "$BIN_DIR/$tool"
done
if [[ $PREFIX != /usr/local ]]; then
    run_cmd "${SUDO[@]}" sed -i "s|/usr/local/bin|$PREFIX/bin|g" "$BIN_DIR/soopr-greeter-session"
fi
for module in soopr_version.py greetd_client.py soopr_login.py soopr_auth.py soopr_signin.py; do
    run_cmd "${SUDO[@]}" install -Dm644 "$REPO_ROOT/packaging/$module" "$BIN_DIR/$module"
done
run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/soopr-minimized-dock" "${BIN_DIR}/soopr-minimized-dock"
run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/soopr-power" "${BIN_DIR}/soopr-power"
run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/soopr-launcher" "${BIN_DIR}/soopr-launcher"
run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/soopr-files" "${BIN_DIR}/soopr-files"
for helper in soopr-record xdg-desktop-portal-soopr; do
    run_cmd "${SUDO[@]}" install -Dm755 "$REPO_ROOT/packaging/$helper" "$BIN_DIR/$helper"
done
run_cmd "${SUDO[@]}" install -Dm644 "$REPO_ROOT/packaging/soopr.portal" "$DESTDIR/usr/share/xdg-desktop-portal/portals/soopr.portal"
portal_service=org.freedesktop.impl.portal.desktop.soopr.service
run_cmd "${SUDO[@]}" install -Dm644 "$REPO_ROOT/packaging/$portal_service" "$DESTDIR/usr/share/dbus-1/services/$portal_service"
if [[ $PREFIX != /usr/local ]]; then
    run_cmd "${SUDO[@]}" sed -i "s|/usr/local/bin|$PREFIX/bin|g" "$DESTDIR/usr/share/dbus-1/services/$portal_service"
fi
run_cmd "${SUDO[@]}" install -Dm644 "$REPO_ROOT/packaging/soopr-portals.conf" "$DESTDIR/etc/xdg/xdg-desktop-portal/soopr-portals.conf"
if [[ -z "$DESTDIR" ]]; then
    run_as_target_user bash -s -- "$REPO_ROOT/packaging/soopr-portals.conf" <<'PORTAL'
set -eu
file="${XDG_CONFIG_HOME:-$HOME/.config}/xdg-desktop-portal/soopr-portals.conf"
if [[ -f "$file" ]] && ! cmp -s "$1" "$file"; then
    cp -p "$file" "$file.bak.$(date +%Y%m%d-%H%M%S)"
fi
install -Dm644 "$1" "$file"
PORTAL
fi
run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr_files_core.py" "${BIN_DIR}/soopr_files_core.py"
run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr-files.desktop" "${APPS_DIR}/soopr-files.desktop"

if (( COMP_PANELS || COMP_SETTINGS_SWAP )); then
    run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/soopr-hotspot-helper" "${LIB_SOOPR_DIR}/soopr-hotspot-helper"
    run_cmd "${SUDO[@]}" install -Dm644 "$REPO_ROOT/packaging/soopr-hotspot.service" \
        "$DESTDIR/usr/lib/systemd/system/soopr-hotspot.service"
    if (( USE_SYSTEMD )); then
        run_cmd "${SUDO[@]}" systemctl daemon-reload
    fi
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/org.soopr.hotspot.policy" "${POLKIT_DIR}/org.soopr.hotspot.policy"
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/90-soopr-hotspot.conf" \
        "${DESTDIR}/etc/NetworkManager/conf.d/90-soopr-hotspot.conf"
    if [[ -z "$DESTDIR" ]] && { command -v nmcli >/dev/null || (( DRY_RUN )); }; then
        run_cmd "${SUDO[@]}" nmcli general reload conf || log_warn "Reload NetworkManager configuration before sharing Wi-Fi."
    fi
    for module in soopr_network.py soopr_wifi.py soopr_sound.py; do
        run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/$module" "${BIN_DIR}/$module"
    done
fi

if [[ "${COMP_PANELS}" -eq 1 ]]; then
    for panel in \
        soopr-wallpaper-picker \
        soopr-quick-settings \
        soopr-clock \
        soopr-monitor \
        soopr-sysmon \
        soopr-check-updates \
        soopr-spotlight \
        soopr-clipboard \
        soopr-screenshot
    do
        run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/${panel}" "${BIN_DIR}/${panel}"
    done
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr_popup.py" "${BIN_DIR}/soopr_popup.py"
fi

if [[ "${COMP_SETTINGS_SWAP}" -eq 1 ]]; then
    run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/soopr-settings" "${BIN_DIR}/soopr-settings"
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr_updates.py" "${BIN_DIR}/soopr_updates.py"
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr_swap.py" "${BIN_DIR}/soopr_swap.py"
    # Keep privileged helpers and their local imports outside user-writable PATH prefixes.
    run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/soopr-swap-helper" \
        "${LIB_SOOPR_DIR}/soopr-swap-helper"
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr_swap.py" \
        "${LIB_SOOPR_DIR}/soopr_swap.py"
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/org.soopr.swap.policy" \
        "${POLKIT_DIR}/org.soopr.swap.policy"
fi

if [[ "${COMP_SOOPY}" -eq 1 ]]; then
    log_step "Installing Soopy glass app shop & PolicyKit helper..."
    run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/soopy" "${BIN_DIR}/soopy"
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopy_store.py" "${BIN_DIR}/soopy_store.py"
    run_cmd "${SUDO[@]}" install -Dm755 "${REPO_ROOT}/packaging/soopy-helper" \
        "${LIB_SOOPR_DIR}/soopy-helper"
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/org.soopr.soopy.policy" \
        "${POLKIT_DIR}/org.soopr.soopy.policy"
    run_cmd "${SUDO[@]}" install -Dm644 "$REPO_ROOT/packaging/50-soopr-soopy.rules" \
        "$DESTDIR/etc/polkit-1/rules.d/50-soopr-soopy.rules"
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopy.desktop" \
        "${APPS_DIR}/soopy.desktop"
fi

install_cursor_theme() (
    local theme="$1" tmp
    local releases="https://github.com/catppuccin/cursors/releases/download/v2.0.0"
    tmp="$(mktemp -d)" || return 1
    trap 'rm -rf -- "$tmp"' EXIT
    curl -fsSL --retry 2 --max-time 60 "$releases/$theme.zip" -o "$tmp/theme.zip" &&
        unzip -qo "$tmp/theme.zip" -d "$tmp" &&
        [[ -d "$tmp/$theme/cursors" ]] &&
        "${SUDO[@]}" install -d /usr/share/icons &&
        "${SUDO[@]}" cp -R -- "$tmp/$theme" /usr/share/icons/
)

if [[ "${OFFLINE}" -eq 0 && "${COMP_CURSORS}" -eq 1 && "${SKIP_DEPS}" -eq 0 && -z "${DESTDIR}" ]]; then
    for theme in catppuccin-mocha-light-cursors catppuccin-latte-dark-cursors; do
        if [[ "${DRY_RUN}" -eq 1 ]]; then
            printf "  %s[dry-run]%s install cursor theme %s\n" "${C_DIM}" "${C_RESET}" "${theme}"
        else
            install_cursor_theme "${theme}" || log_warn "could not install ${theme}"
        fi
    done
fi

# ------------------------------------------------------------------------------
# 4. Install Session Entry, Themes, Templates, Wallpapers, Catalog & Defaults
# ------------------------------------------------------------------------------
log_step "Installing Wayland session entry to ${SESSIONS_DIR}/soopr.desktop..."
run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/packaging/soopr.desktop" "${SESSIONS_DIR}/soopr.desktop"

log_step "Installing theme presets, templates, wallpapers, and portable defaults to ${SHARE_DIR}..."
run_cmd "${SUDO[@]}" install -d \
    "${SHARE_DIR}/themes" \
    "${SHARE_DIR}/templates" \
    "${SHARE_DIR}/wallpapers" \
    "${SHARE_DIR}/defaults" \
    "${SHARE_DIR}/defaults/soopy"

for notice in LICENSE-APACHE LICENSE-MIT THIRD-PARTY-NOTICES.md BRAND_POLICY.md ASSETS.md DEPENDENCY-LICENSES.txt; do
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/$notice" "${DESTDIR}${PREFIX}/share/licenses/soopr/$notice"
done

for asset in dock.json soopr-mark-white.svg soopr-mark-cyan.svg soopr-kitty.svg; do
    if [[ -f "${REPO_ROOT}/assets/branding/$asset" ]]; then
        run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/assets/branding/$asset" "${SHARE_DIR}/branding/$asset"
    else
        log_warn "Missing branding asset $asset. Keeping any installed copy."
    fi
done

for f in "${REPO_ROOT}"/assets/themes/*.toml; do
    run_cmd "${SUDO[@]}" install -Dm644 "${f}" "${SHARE_DIR}/themes/$(basename "${f}")"
done

for f in "${REPO_ROOT}"/assets/templates/*.j2; do
    run_cmd "${SUDO[@]}" install -Dm644 "${f}" "${SHARE_DIR}/templates/$(basename "${f}")"
done

shopt -s nullglob
for wall_dir in "${REPO_ROOT}/assets/wallpaper" "${REPO_ROOT}/assets/wallpapers"; do
    if [[ -d "${wall_dir}" ]]; then
        for f in "${wall_dir}"/*; do
            if [[ -f "${f}" ]]; then
                run_cmd "${SUDO[@]}" install -Dm644 "${f}" "${SHARE_DIR}/wallpapers/$(basename "${f}")"
            fi
        done
    fi
done
shopt -u nullglob

run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/defaults/soopr.toml" "${SHARE_DIR}/defaults/soopr.toml"
if (( ! DRY_RUN )); then
    printf '%s\n' "$VERSION" | "${SUDO[@]}" install -Dm644 /dev/stdin "$SHARE_DIR/VERSION"
    sed "s/@VERSION@/$VERSION/g" "$REPO_ROOT/defaults/soopy/catalog.json" |
        "${SUDO[@]}" install -Dm644 /dev/stdin "$SHARE_DIR/defaults/soopy/catalog.json"
fi

for rel in \
    waybar/config.jsonc \
    waybar/style.css \
    swaync/config.json \
    swaync/style.css \
    mako/config \
    gtk-3.0/gtk.css \
    gtk-4.0/gtk.css \
    kitty/kitty.conf \
    fish/conf.d/soopr.fish \
    fastfetch/config.jsonc \
    fuzzel/fuzzel.ini \
    hypr/hypridle.conf \
    hypr/hyprlock.conf
do
    run_cmd "${SUDO[@]}" install -Dm644 "${REPO_ROOT}/defaults/${rel}" "${SHARE_DIR}/defaults/${rel}"
done

# ------------------------------------------------------------------------------
# 5. User Configuration Bootstrap / Non-Destructive .bak Refresh
# ------------------------------------------------------------------------------
SOOPRCTL_EXEC="${BIN_SOURCE_DIR}/sooprctl"
if [[ ! -x "${SOOPRCTL_EXEC}" && -x "${BIN_DIR}/sooprctl" ]]; then
    SOOPRCTL_EXEC="${BIN_DIR}/sooprctl"
fi

if [[ "${UPDATE_CONFIGS}" -eq 1 ]]; then
    log_step "Updating user configs with timestamped .bak backups via sooprctl init --update-configs..."
    run_as_target_user "${SOOPRCTL_EXEC}" init --update-configs --theme "${PRESET}"
elif [[ "${BOOTSTRAP_USER}" -eq 1 ]]; then
    log_step "Bootstrapping user configuration via sooprctl init..."
    run_as_target_user "${SOOPRCTL_EXEC}" init --theme "${PRESET}"
fi

if [[ -z "${DESTDIR}" ]]; then
    if [[ "${DRY_RUN}" -eq 0 ]] && command -v update-desktop-database >/dev/null 2>&1; then
        "${SUDO[@]}" update-desktop-database "${APPS_DIR}" >/dev/null 2>&1 || true
    fi
    if command -v xdg-mime >/dev/null 2>&1 || (( DRY_RUN )); then
        log_step "Registering the configured inode/directory handler..."
        manager_desktop=soopr-files.desktop
        if (( ! DRY_RUN )); then
            # Preserve the preference across reinstalls. Only accept known desktop IDs.
            manager=$(run_as_target_user python3 -I -c '
import os, pathlib, tomllib
path = pathlib.Path(os.getenv("XDG_CONFIG_HOME") or pathlib.Path.home() / ".config") / "soopr/soopr.toml"
if path.is_file():
    print(tomllib.loads(path.read_text()).get("default_apps", {}).get("file_manager", ""))
' 2>/dev/null) || manager=""
            case "$manager" in
                dolphin) manager_desktop=org.kde.dolphin.desktop ;;
                thunar) manager_desktop=thunar.desktop ;;
                nautilus) manager_desktop=org.gnome.Nautilus.desktop ;;
            esac
        fi
        run_as_target_user xdg-mime default "$manager_desktop" inode/directory ||
            log_warn "Could not register default inode/directory handler via xdg-mime."
    fi
fi

if (( ! SKIP_DEPS && USE_SYSTEMD )) && { command -v pacman >/dev/null || (( DRY_RUN )); }; then
    setup_networkmanager || log_warn "Could not finish NetworkManager setup. Check NetworkManager.service."
fi
if [[ -z "$DESTDIR" && "$PROFILE" == recommended ]] &&
   (( BOOTSTRAP_USER || UPDATE_CONFIGS || (! USE_TUI && ! SKIP_DEPS) )); then
    setup_kitty
fi
setup_greeter

printf "\n"
if [[ "${DRY_RUN}" -eq 1 ]]; then
    log_step "soopr v${VERSION} dry-run complete! Remove --dry-run to execute installation."
else
    log_step "soopr v${VERSION} installation complete! (${PROFILE} profile · ${HW_TIER_LABEL} tier)"
fi
echo "    File Manager           : Press Super+E, click the Dock folder icon, or run 'soopr-files'"
if [[ "${COMP_SOOPY}" -eq 1 ]]; then
    echo "    App Shop               : Click the Dock shopping-bag icon or run 'soopy'"
fi
