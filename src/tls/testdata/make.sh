#!/usr/bin/env bash
# Makes chains.pem and leaf-key.der, the certificates of src/tls/tests.rs, with OpenSSL 3.0.
set -euo pipefail
out=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
: > "$out/chains.pem"

key() { openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$1.key"; }

# cert <name> <common name> <key> <issuer, or - for self-signed> <days> [extension...]
# Without an extension the certificate is of version 1.
cert() {
  local name=$1 subject=$2 key=$3 issuer=$4 days=$5
  shift 5
  printf '%s\n' "$@" > ext
  [[ -e $key.key ]] || key "$key"
  openssl req -new -key "$key.key" -subj "/O=cielR test/CN=$subject" -out csr
  local signer=(-signkey "$key.key")
  [[ $issuer == - ]] || signer=(-CA "$issuer.pem" -CAkey "$issuer.key" -CAcreateserial)
  local extensions=()
  [[ $# == 0 ]] || extensions=(-extfile ext)
  openssl x509 -req -in csr "${signer[@]}" -days "$days" -sha256 "${extensions[@]}" -out "$name.pem" 2> /dev/null
  [[ -e $name.key ]] || cp "$key.key" "$name.key"
  { echo "# $name"; cat "$name.pem"; } >> "$out/chains.pem"
}

long=36500
ca=basicConstraints=critical,CA:TRUE
san=subjectAltName=DNS:good.test,IP:127.0.0.1,IP:0:0:0:0:0:0:0:1
server=extendedKeyUsage=serverAuth

cert root-a       "Root A"       root-a       - $long $ca
cert root-a2      "Root A"       root-a2      - $long $ca
cert root-names   "Root Names"   root-names   - $long $ca "nameConstraints=critical,permitted;DNS:good.test,permitted;IP:127.0.0.0/255.0.0.0"
cert root-v1      "Root V1"      root-v1      - $long
cert root-old     "Root Old"     root-old     - $long $ca
cert root-new     "Root New"     root-new     - $long $ca
cert root-long    "Root Long$(printf '/OU=%060d' {1..9})" root-long - $long $ca
cert root-fake    "Root A"       root-fake    - $long $ca
cert root-unknown "Root Unknown" root-unknown - $long $ca

cert cross-new      "Root New"     root-new     root-old     $long $ca
cert middle-a       "Middle A"     middle-a     root-a       $long $ca
cert middle-expired "Middle A"     middle-a     root-a       1     $ca
cert middle-a2      "Middle A2"    middle-a2    root-a2      $long $ca
cert middle-names   "Middle Names" middle-names root-names   $long $ca
cert middle-new     "Middle New"   middle-new   root-new     $long $ca
cert middle-fake    "Middle Fake"  middle-fake  root-fake    $long $ca
cert middle-not-ca  "Middle Not"   middle-not   root-a       $long basicConstraints=CA:FALSE

cert leaf-a         "leaf" leaf middle-a      $long "$san" $server
cert leaf-expired   "leaf" leaf middle-a      1     "$san" $server
cert leaf-client    "leaf" leaf middle-a      $long "$san" extendedKeyUsage=clientAuth
cert leaf-ca        "leaf" leaf middle-a      $long "$san" $ca
cert leaf-a2        "leaf" leaf middle-a2     $long "$san"
cert leaf-names     "leaf" leaf middle-names  $long subjectAltName=DNS:good.test
cert leaf-bad-name  "leaf" leaf middle-names  $long subjectAltName=DNS:good.test,DNS:bad.test
cert leaf-new       "leaf" leaf middle-new    $long "$san"
cert leaf-fake      "leaf" leaf middle-fake   $long "$san"
cert leaf-not-ca    "leaf" leaf middle-not-ca $long "$san"
cert leaf-direct    "leaf" leaf root-a        $long "$san"
cert leaf-v1        "leaf" leaf root-v1       $long "$san"
cert leaf-long      "leaf" leaf root-long     $long "$san"
cert leaf-unknown   "leaf" leaf root-unknown  $long "$san"
cert leaf-self      "leaf" leaf -             $long "$san"

openssl pkcs8 -topk8 -nocrypt -in leaf.key -outform DER -out "$out/leaf-key.der"
