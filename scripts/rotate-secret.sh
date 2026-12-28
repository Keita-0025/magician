#!/usr/bin/env bash
set -euo pipefail

# One-command GCP Secret Manager rotation for Magician Cloud Run backend.
# Bash 3.2+ compatible (macOS & Linux).
# Never echoes secret material to stdout/stderr or passes secrets via CLI arguments.

PROJECT="daily-report-5736d"
REGION="asia-northeast1"
SERVICE="magician-api"
SECRET_KEY=""
VALUE_FILE=""
DRY_RUN=0

usage() {
  cat <<'EOF'
Usage: scripts/rotate-secret.sh --secret <key> [options]

Options:
  --secret <key>        Secret to rotate (required):
                          api-token   -> magician-api-token   (API_AUTH_TOKEN)
                          gemini-key  -> magician-gemini-key  (GEMINI_API_KEY)
                          ig-verify   -> magician-ig-verify   (INSTAGRAM_VERIFY_TOKEN)
                          ig-secret   -> magician-ig-secret   (INSTAGRAM_APP_SECRET)
                          ig-token    -> magician-ig-token    (INSTAGRAM_ACCESS_TOKEN)
                          db-url      -> magician-db-url      (DATABASE_URL)
  --value-file <path>   Path to regular, non-symlink file containing the new secret value.
                        Required for externally issued secrets (gemini-key, ig-secret, ig-token, db-url).
                        Optional for api-token and ig-verify (auto-generates a 256-bit random hex token if omitted).
  --project <id>        GCP project ID (default: daily-report-5736d)
  --region <region>     Cloud Run region (default: asia-northeast1)
  --service <name>      Cloud Run service name (default: magician-api)
  --dry-run             Print planned rotation steps without mutating GCP
  -h, --help            Show this help message
EOF
}

die() {
  echo "error: $*" >&2
  exit 1
}

require_cmd() {
  command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --project)
      [[ $# -ge 2 ]] || die "--project requires a value"
      PROJECT="$2"
      shift 2
      ;;
    --region)
      [[ $# -ge 2 ]] || die "--region requires a value"
      REGION="$2"
      shift 2
      ;;
    --service)
      [[ $# -ge 2 ]] || die "--service requires a value"
      SERVICE="$2"
      shift 2
      ;;
    --secret)
      [[ $# -ge 2 ]] || die "--secret requires a value"
      SECRET_KEY="$2"
      shift 2
      ;;
    --value-file)
      [[ $# -ge 2 ]] || die "--value-file requires a value"
      VALUE_FILE="$2"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown option: $1 (use --help for usage)"
      ;;
  esac
done

[[ -n "$SECRET_KEY" ]] || die "--secret is required (use --help for usage)"

SECRET_NAME=""
ENV_VAR=""
ALLOW_AUTOGEN=0

case "$SECRET_KEY" in
  api-token)
    SECRET_NAME="magician-api-token"
    ENV_VAR="API_AUTH_TOKEN"
    ALLOW_AUTOGEN=1
    ;;
  gemini-key)
    SECRET_NAME="magician-gemini-key"
    ENV_VAR="GEMINI_API_KEY"
    ALLOW_AUTOGEN=0
    ;;
  ig-verify)
    SECRET_NAME="magician-ig-verify"
    ENV_VAR="INSTAGRAM_VERIFY_TOKEN"
    ALLOW_AUTOGEN=1
    ;;
  ig-secret)
    SECRET_NAME="magician-ig-secret"
    ENV_VAR="INSTAGRAM_APP_SECRET"
    ALLOW_AUTOGEN=0
    ;;
  ig-token)
    SECRET_NAME="magician-ig-token"
    ENV_VAR="INSTAGRAM_ACCESS_TOKEN"
    ALLOW_AUTOGEN=0
    ;;
  db-url)
    SECRET_NAME="magician-db-url"
    ENV_VAR="DATABASE_URL"
    ALLOW_AUTOGEN=0
    ;;
  *)
    die "unsupported --secret value: $SECRET_KEY (expected: api-token|gemini-key|ig-verify|ig-secret|ig-token|db-url)"
    ;;
esac

validate_value_file_fd() {
  local src_path="$1"
  local dst_path="${2:-}"
  require_cmd python3
  python3 - "$src_path" "$dst_path" <<'PY'
import errno, os, stat, sys

MAX_SECRET_BYTES = 64 * 1024
src_path = sys.argv[1]
dst_path = sys.argv[2]

if not src_path:
    sys.stderr.write("error: --value-file path must not be empty\n")
    sys.exit(1)

flags = os.O_RDONLY
if hasattr(os, "O_NOFOLLOW"):
    flags |= os.O_NOFOLLOW

try:
    fd = os.open(src_path, flags)
except OSError as exc:
    if exc.errno == errno.ELOOP:
        sys.stderr.write(f"error: --value-file must not be a symlink: {src_path}\n")
    else:
        sys.stderr.write(f"error: cannot open --value-file '{src_path}': {exc.strerror}\n")
    sys.exit(1)

try:
    st = os.fstat(fd)
    if not stat.S_ISREG(st.st_mode):
        sys.stderr.write(f"error: --value-file must be a regular file: {src_path}\n")
        sys.exit(1)
    if st.st_size > MAX_SECRET_BYTES:
        sys.stderr.write("error: --value-file exceeds maximum allowed size (64 KiB)\n")
        sys.exit(1)
    raw_bytes = os.read(fd, MAX_SECRET_BYTES + 1)
    if len(raw_bytes) > MAX_SECRET_BYTES:
        sys.stderr.write("error: --value-file exceeds maximum allowed size (64 KiB)\n")
        sys.exit(1)
finally:
    os.close(fd)

try:
    text = raw_bytes.decode("utf-8")
except UnicodeDecodeError:
    sys.stderr.write("error: --value-file must be valid UTF-8 text\n")
    sys.exit(1)

value = text.rstrip("\r\n")
if not value or not value.strip():
    sys.stderr.write("error: secret value must not be empty or whitespace-only\n")
    sys.exit(1)
if "\n" in value or "\r" in value:
    sys.stderr.write("error: secret value must be a single line\n")
    sys.exit(1)

if dst_path:
    out_fd = os.open(dst_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        os.write(out_fd, value.encode("utf-8"))
    finally:
        os.close(out_fd)
PY
}

if [[ -n "$VALUE_FILE" ]]; then
  # Fast shell pre-check plus atomic O_NOFOLLOW + fstat validation in Python.
  [[ ! -L "$VALUE_FILE" ]] || die "--value-file must not be a symlink: $VALUE_FILE"
  [[ -f "$VALUE_FILE" ]] || die "--value-file must be a regular file: $VALUE_FILE"
elif [[ "$ALLOW_AUTOGEN" -eq 0 && "$DRY_RUN" -eq 0 ]]; then
  die "--value-file is required for externally issued secret '$SECRET_KEY'"
fi

umask 077
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/magician-rotate.XXXXXX")"
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

NEW_SECRET_FILE="${TMP_DIR}/new_secret"
OLD_SECRET_FILE="${TMP_DIR}/old_secret"
CURL_CFG_FILE="${TMP_DIR}/curl_cfg"

prepare_new_secret_file() {
  if [[ -n "$VALUE_FILE" ]]; then
    validate_value_file_fd "$VALUE_FILE" "$NEW_SECRET_FILE"
  else
    if command -v openssl >/dev/null 2>&1; then
      openssl rand -hex 32 | tr -d '\r\n' > "$NEW_SECRET_FILE"
    elif command -v python3 >/dev/null 2>&1; then
      python3 -c 'import secrets, sys; sys.stdout.write(secrets.token_hex(32))' > "$NEW_SECRET_FILE"
    else
      die "neither openssl nor python3 is available to generate a secure random secret"
    fi
    chmod 600 "$NEW_SECRET_FILE"
  fi
  [[ -s "$NEW_SECRET_FILE" ]] || die "prepared secret value is empty"
}

if [[ "$DRY_RUN" -eq 1 ]]; then
  if [[ -n "$VALUE_FILE" ]]; then
    validate_value_file_fd "$VALUE_FILE" ""
  fi

  source_desc="auto-generate 256-bit random hex token"
  if [[ -n "$VALUE_FILE" ]]; then
    source_desc="read regular non-symlink file via O_NOFOLLOW (--value-file validated)"
  elif [[ "$ALLOW_AUTOGEN" -eq 0 ]]; then
    source_desc="require --value-file <path> (externally issued secret)"
  fi

  case "$SECRET_KEY" in
    api-token)
      verify_desc="GET /healthz (200), GET /api/recipes with previous token (401), GET /api/recipes with new token (200), POST /api/auth/login with new passcode (200)"
      ;;
    ig-verify)
      verify_desc="GET /healthz (200) and GET /api/webhook/instagram challenge with new verify token (200 + matching challenge)"
      ;;
    *)
      verify_desc="GET /healthz (200) on newly deployed Cloud Run revision"
      ;;
  esac

  cat <<EOF
[dry-run] Magician secret rotation plan
  GCP Project     : ${PROJECT}
  Cloud Run       : ${SERVICE} (${REGION})
  Secret Key      : ${SECRET_KEY}
  Secret Manager  : ${SECRET_NAME}
  Env Binding     : ${ENV_VAR}=${SECRET_NAME}:<new-version>

Planned steps:
  1. Prepare secret material (${source_desc}; written only to mode-0600 temp file, never printed).
  2. List currently non-DESTROYED (ENABLED/DISABLED) versions of '${SECRET_NAME}' and current Cloud Run revision.
  3. Add new Secret Manager version:
       gcloud secrets versions add ${SECRET_NAME} --project=${PROJECT} --data-file=<temp-0600-file>
  4. Roll out new Cloud Run revision pinned to explicit version <new-version>:
       gcloud run services update ${SERVICE} --project=${PROJECT} --region=${REGION} \\
         --update-secrets=${ENV_VAR}=${SECRET_NAME}:<new-version> \\
         --update-labels=rotated-${SECRET_KEY}=<utc-timestamp>
  5. Verify live Cloud Run endpoint (with retries & timeouts; rolls back & disables <new-version> on failure):
       ${verify_desc}
  6. Destroy superseded Secret Manager versions (keeping total active versions within the 6-version free tier):
       gcloud secrets versions destroy <old-version> --secret=${SECRET_NAME} --project=${PROJECT} --quiet
EOF
  exit 0
fi

require_cmd gcloud
require_cmd curl
require_cmd python3

echo "[1/6] Preparing new secret material for '${SECRET_NAME}' (value is never printed)..."
prepare_new_secret_file

echo "[2/6] Inspecting existing non-DESTROYED versions of '${SECRET_NAME}' and active revision..."
OLD_VERSIONS_RAW="$(
  gcloud secrets versions list "$SECRET_NAME" \
    --project="$PROJECT" \
    --filter="state!=DESTROYED" \
    --format="value(name.basename())"
)"

PREV_REVISION="$(
  gcloud run services describe "$SERVICE" \
    --project="$PROJECT" \
    --region="$REGION" \
    --format="value(status.latestReadyRevisionName)" || true
)"

HAS_OLD_SECRET=0
if [[ "$SECRET_KEY" == "api-token" && -n "$OLD_VERSIONS_RAW" ]]; then
  if gcloud secrets versions access latest --secret="$SECRET_NAME" --project="$PROJECT" > "$OLD_SECRET_FILE" 2>/dev/null; then
    chmod 600 "$OLD_SECRET_FILE"
    if [[ -s "$OLD_SECRET_FILE" ]] && ! cmp -s "$OLD_SECRET_FILE" "$NEW_SECRET_FILE"; then
      HAS_OLD_SECRET=1
    fi
  fi
fi

echo "[3/6] Adding new Secret Manager version to '${SECRET_NAME}'..."
NEW_VERSION_FULL="$(
  gcloud secrets versions add "$SECRET_NAME" \
    --project="$PROJECT" \
    --data-file="$NEW_SECRET_FILE" \
    --format="value(name)"
)"
NEW_VERSION="${NEW_VERSION_FULL##*/}"
[[ -n "$NEW_VERSION" ]] || die "failed to determine newly added Secret Manager version"
echo "      Added version: ${NEW_VERSION}"

rollback_on_failure() {
  local reason="$1"
  echo "error: ${reason}" >&2
  echo "Attempting rollback (disabling version ${NEW_VERSION} and preserving superseded versions)..." >&2
  if [[ -n "$PREV_REVISION" ]]; then
    gcloud run services update-traffic "$SERVICE" \
      --project="$PROJECT" \
      --region="$REGION" \
      --to-revisions="${PREV_REVISION}=100" \
      --quiet >/dev/null 2>&1 || echo "warning: automatic Cloud Run traffic rollback to ${PREV_REVISION} failed; inspect revisions manually" >&2
  fi
  gcloud secrets versions disable "$NEW_VERSION" \
    --secret="$SECRET_NAME" \
    --project="$PROJECT" \
    --quiet >/dev/null 2>&1 || echo "warning: failed to disable version ${NEW_VERSION}" >&2
  exit 1
}

echo "[4/6] Rolling out Cloud Run service '${SERVICE}' (${REGION}) pinned to version ${NEW_VERSION}..."
ROTATED_TS="$(date -u +%Y%m%d%H%M%S)"
if ! gcloud run services update "$SERVICE" \
  --project="$PROJECT" \
  --region="$REGION" \
  --update-secrets="${ENV_VAR}=${SECRET_NAME}:${NEW_VERSION}" \
  --update-labels="rotated-${SECRET_KEY}=${ROTATED_TS}" \
  --quiet; then
  rollback_on_failure "Cloud Run rollout failed for ${SECRET_NAME}:${NEW_VERSION}"
fi

SERVICE_URL="$(
  gcloud run services describe "$SERVICE" \
    --project="$PROJECT" \
    --region="$REGION" \
    --format="value(status.url)"
)"
[[ -n "$SERVICE_URL" ]] || rollback_on_failure "failed to resolve Cloud Run service URL"
SERVICE_URL="${SERVICE_URL%/}"

curl_status_with_retry() {
  local expected="$1"
  shift
  local attempt=1
  local status="000"
  while [[ "$attempt" -le 3 ]]; do
    status="$(curl -sS --connect-timeout 10 --max-time 30 "$@" -w '%{http_code}' || echo "000")"
    if [[ "$status" == "$expected" ]]; then
      echo "$status"
      return 0
    fi
    if [[ "$attempt" -lt 3 ]]; then
      sleep 2
    fi
    attempt=$((attempt + 1))
  done
  echo "$status"
  return 1
}

write_curl_bearer_config() {
  local token_file="$1"
  python3 - "$token_file" "$CURL_CFG_FILE" <<'PY'
import pathlib, sys
token = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8").strip()
escaped = token.replace("\\", "\\\\").replace('"', '\\"')
cfg = pathlib.Path(sys.argv[2])
cfg.write_text(f'header = "Authorization: Bearer {escaped}"\n', encoding="utf-8")
PY
  chmod 600 "$CURL_CFG_FILE"
}

echo "[5/6] Verifying live endpoint (${SERVICE_URL})..."
HEALTH_STATUS="$(curl_status_with_retry 200 -o /dev/null "${SERVICE_URL}/healthz")" || \
  rollback_on_failure "health check failed: expected HTTP 200, got ${HEALTH_STATUS}"

case "$SECRET_KEY" in
  api-token)
    if [[ "$HAS_OLD_SECRET" -eq 1 ]]; then
      write_curl_bearer_config "$OLD_SECRET_FILE"
      OLD_STATUS="$(curl_status_with_retry 401 -K "$CURL_CFG_FILE" -o /dev/null "${SERVICE_URL}/api/recipes")" || \
        rollback_on_failure "old api-token was not rejected: expected HTTP 401, got ${OLD_STATUS}"
      echo "      Verified old token rejected (HTTP 401)."
    fi

    write_curl_bearer_config "$NEW_SECRET_FILE"
    NEW_STATUS="$(curl_status_with_retry 200 -K "$CURL_CFG_FILE" -o /dev/null "${SERVICE_URL}/api/recipes")" || \
      rollback_on_failure "new api-token check failed: expected HTTP 200, got ${NEW_STATUS}"
    echo "      Verified new token accepted on /api/recipes (HTTP 200)."

    LOGIN_BODY_FILE="${TMP_DIR}/login_payload.json"
    python3 - "$NEW_SECRET_FILE" "$LOGIN_BODY_FILE" <<'PY'
import json, pathlib, sys
passcode = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8").strip()
pathlib.Path(sys.argv[2]).write_text(json.dumps({"passcode": passcode}), encoding="utf-8")
PY
    chmod 600 "$LOGIN_BODY_FILE"
    LOGIN_STATUS="$(
      curl_status_with_retry 200 -X POST \
        -H "Content-Type: application/json" \
        --data-binary "@${LOGIN_BODY_FILE}" \
        -o /dev/null \
        "${SERVICE_URL}/api/auth/login"
    )" || rollback_on_failure "passcode login check failed: expected HTTP 200, got ${LOGIN_STATUS}"
    echo "      Verified /api/auth/login accepted new passcode (HTTP 200)."
    ;;

  ig-verify)
    CHALLENGE="rotate-verify-${ROTATED_TS}"
    python3 - "$NEW_SECRET_FILE" "$CURL_CFG_FILE" "$SERVICE_URL" "$CHALLENGE" <<'PY'
import pathlib, sys, urllib.parse
token = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8").strip()
base = sys.argv[3]
challenge = sys.argv[4]
query = urllib.parse.urlencode({
    "hub.mode": "subscribe",
    "hub.verify_token": token,
    "hub.challenge": challenge,
})
url = f"{base}/api/webhook/instagram?{query}"
escaped = url.replace("\\", "\\\\").replace('"', '\\"')
pathlib.Path(sys.argv[2]).write_text(f'url = "{escaped}"\n', encoding="utf-8")
PY
    chmod 600 "$CURL_CFG_FILE"
    CHALLENGE_RESP_FILE="${TMP_DIR}/challenge_resp"
    VERIFY_STATUS="$(curl_status_with_retry 200 -K "$CURL_CFG_FILE" -o "$CHALLENGE_RESP_FILE")" || \
      rollback_on_failure "webhook verify challenge failed: expected HTTP 200, got ${VERIFY_STATUS}"
    [[ "$(cat "$CHALLENGE_RESP_FILE")" == "$CHALLENGE" ]] || \
      rollback_on_failure "webhook verify challenge body mismatch"
    echo "      Verified Instagram webhook challenge (HTTP 200)."
    ;;

  *)
    echo "      Verified /healthz (HTTP 200) on updated revision."
    ;;
esac

echo "[6/6] Destroying superseded Secret Manager versions of '${SECRET_NAME}'..."
DESTROYED=0
if [[ -n "$OLD_VERSIONS_RAW" ]]; then
  while IFS= read -r ver; do
    if [[ -n "$ver" && "$ver" != "$NEW_VERSION" ]]; then
      gcloud secrets versions destroy "$ver" \
        --secret="$SECRET_NAME" \
        --project="$PROJECT" \
        --quiet
      DESTROYED=$((DESTROYED + 1))
    fi
  done <<< "$OLD_VERSIONS_RAW"
fi

echo "Done: rotated '${SECRET_NAME}' to version ${NEW_VERSION} (destroyed ${DESTROYED} superseded version(s))."
if [[ "$SECRET_KEY" == "api-token" && -z "$VALUE_FILE" ]]; then
  echo "Note: the generated passcode was not printed. Read it securely when needed via:"
  echo "  gcloud secrets versions access latest --secret=${SECRET_NAME} --project=${PROJECT}"
fi
