#!/usr/bin/env bash
# Prepares $PARITY_WORK for parity/compose.yml: an RS256 key, its JWKS, the backend stub and
# access tokens (tokens.env) for the parity requests. Sourced by scripts/parity-check.sh.
set -euo pipefail
: "${PARITY_WORK:?}"
mkdir -p "$PARITY_WORK/srv"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
hex_b64url() { tr -d '\n' | perl -e 'local $/; print pack("H*", <STDIN>)' | b64url; }
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$PARITY_WORK/key.pem" 2>/dev/null
MODULUS=$(openssl rsa -in "$PARITY_WORK/key.pem" -noout -modulus | cut -d= -f2 | hex_b64url)
EXPONENT=$(printf '010001' | hex_b64url)
KID="parity-key"
printf '{"keys":[{"kty":"RSA","use":"sig","alg":"RS256","kid":"%s","n":"%s","e":"%s"}]}' \
  "$KID" "$MODULUS" "$EXPONENT" > "$PARITY_WORK/srv/jwks.json"
cp "$(dirname "$0")/../parity/backend-stub.sh" "$PARITY_WORK/srv/backend-stub.sh"
chmod -R a+rX "$PARITY_WORK/srv"
sign() { # header-json payload-json
  local h p
  h=$(printf '%s' "$1" | b64url); p=$(printf '%s' "$2" | b64url)
  printf '%s.%s.%s' "$h" "$p" "$(printf '%s.%s' "$h" "$p" | openssl dgst -sha256 -sign "$PARITY_WORK/key.pem" -binary | b64url)"
}
now=$(date +%s); exp=$((now + 3600))
hdr=$(printf '{"alg":"RS256","kid":"%s"}' "$KID")
claims() { # sub auth-json extra-json
  printf '{"sub":"%s","auth":%s%s}' "$1" "$2" "$3"
}
client='[{"authority":"ROLE_CLIENT"}]'
{
  echo "TOKEN_CLIENT=$(sign "$hdr" "$(claims parity-client "$client" ",\"iat\":$now,\"exp\":$exp")")"
  echo "TOKEN_ADMIN=$(sign "$hdr" "$(claims parity-admin '[{"authority":"ROLE_ADMIN"}]' ",\"exp\":$exp")")"
  echo "TOKEN_OTHER=$(sign "$hdr" "$(claims other-client "$client" ",\"exp\":$exp")")"
  echo "TOKEN_DOCTOR=$(sign "$hdr" "$(claims parity-doctor '[{"authority":"ROLE_DOCTOR"}]' ",\"exp\":$exp")")"
  echo "TOKEN_STRING_ROLES=$(sign "$hdr" "$(claims parity-client '["ROLE_CLIENT","NOT_A_ROLE"]' ",\"exp\":$exp")")"
  echo "TOKEN_NO_EXP=$(sign "$hdr" "$(claims parity-client "$client" '')")"
  echo "TOKEN_EXPIRED=$(sign "$hdr" "$(claims parity-client "$client" ",\"exp\":$((now - 5))")")"
  echo "TOKEN_NBF_FUTURE=$(sign "$hdr" "$(claims parity-client "$client" ",\"nbf\":$((now + 600)),\"exp\":$exp")")"
  echo "TOKEN_NO_SUB=$(sign "$hdr" "$(printf '{"auth":%s,"exp":%d}' "$client" "$exp")")"
  echo "TOKEN_NO_AUTH=$(sign "$hdr" "$(printf '{"sub":"parity-client","exp":%d}' "$exp")")"
  echo "TOKEN_EMPTY_AUTH=$(sign "$hdr" "$(claims parity-client '[]' ",\"exp\":$exp")")"
  echo "TOKEN_UNKNOWN_KID=$(sign '{"alg":"RS256","kid":"nope"}' "$(claims parity-client "$client" ",\"exp\":$exp")")"
  echo "TOKEN_NO_KID=$(sign '{"alg":"RS256"}' "$(claims parity-client "$client" ",\"exp\":$exp")")"
  p=$(claims parity-admin '[{"authority":"ROLE_ADMIN"}]' ",\"exp\":$exp" | b64url)
  h=$(printf '{"alg":"HS256","kid":"%s"}' "$KID" | b64url)
  echo "TOKEN_HMAC=$h.$p.$(printf '%s.%s' "$h" "$p" | openssl dgst -sha256 -hmac "$MODULUS" -binary | b64url)"
  h=$(printf '{"alg":"none","kid":"%s"}' "$KID" | b64url)
  echo "TOKEN_NONE=$h.$p."
} > "$PARITY_WORK/tokens.env"
