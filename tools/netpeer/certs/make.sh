#!/usr/bin/env bash
# Makes the test PKI that netpeer serves (M25, ADR 0029; M27, ADR 0031):
# keys and certificates in DER. Key generation is random, so this runs only
# to add or replace them deliberately, never in CI; the results are
# committed. Every private key here is public and test-only.
#
# It makes only what is missing, so adding certificates leaves the others
# byte for byte; `--all` removes every key and certificate (but `rsa-2049.key`)
# first and makes them all again.
#
# Validity windows sit around the tests' pinned date, 2024-02-29; the
# valid certificates also cover today, for the interactive smoke test.
#
# Usage: tools/netpeer/certs/make.sh [--all]   (needs OpenSSL 3.4 or later)
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

if [[ "${1:-}" == --all ]]; then
    find . -name '*.der' -o -name '*.key' | grep -v '^./rsa-2049.key$' | xargs rm -f
fi

# key NAME KIND: PKCS#8 DER (what rustls takes); KIND is P-256 (the
# default), P-384, or an RSA size (rsa:2048, rsa:3072, rsa:4096).
key() {
    local name=$1 kind=${2:-P-256}
    [[ -f "$name.key" || -f "$name.der" ]] && return 0
    case "$kind" in
        rsa:*) openssl genpkey -algorithm RSA -pkeyopt "rsa_keygen_bits:${kind#rsa:}" -out "$work/$name.pem" ;;
        *) openssl genpkey -algorithm EC -pkeyopt "ec_paramgen_curve:$kind" -out "$work/$name.pem" ;;
    esac
    openssl pkcs8 -topk8 -nocrypt -in "$work/$name.pem" -outform DER -out "$name.key"
}

# cert NAME SUBJECT-CN ISSUER NOT-BEFORE NOT-AFTER EXTENSIONS [DIGEST]
cert() {
    local name=$1 cn=$2 issuer=$3 from=$4 until=$5 extensions=$6 digest=${7:-sha256}
    [[ -f "$name.der" ]] && return 0
    printf '%b\n' "$extensions" >"$work/$name.ext"
    openssl req -new -key "$name.key" -keyform DER -subj "/CN=$cn" -out "$work/$name.csr"
    local signer=(-CA "$issuer.der" -CAform DER -CAkey "$issuer.key" -CAkeyform DER)
    if [[ "$issuer" == self ]]; then
        signer=(-key "$name.key" -keyform DER)
    fi
    openssl x509 -req -in "$work/$name.csr" "${signer[@]}" "-$digest" \
        -not_before "$from" -not_after "$until" -set_serial "0x$(openssl rand -hex 8)" \
        -extfile "$work/$name.ext" -outform DER -out "$name.der"
}

ca='basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash'
sub_ca="$ca\nauthorityKeyIdentifier=keyid"
leaf='basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid'
peer="$leaf\nsubjectAltName=DNS:peer.axiom.test,IP:10.0.2.2"
# RSA leaves sign the handshake but encipher nothing in TLS 1.3.
rsa_peer="${peer/digitalSignature/digitalSignature,keyEncipherment}"
from=20240101000000Z
until=20360101000000Z

# M25: P-256.
for name in ca intermediate other-ca valid via-intermediate wrong-name expired not-yet-valid unknown-issuer not-a-ca; do
    key "$name"
done
cert ca "Axiom test CA" self $from $until "$ca"
cert intermediate "Axiom test intermediate" ca $from $until "$sub_ca"
cert other-ca "Another CA" self $from $until "$ca"
cert valid "peer.axiom.test" ca $from $until "$peer"
cert via-intermediate "peer.axiom.test" intermediate $from $until "$peer"
cert wrong-name "other.axiom.test" ca $from $until "$leaf\nsubjectAltName=DNS:other.axiom.test"
cert expired "peer.axiom.test" ca 20230101000000Z 20240228000000Z "$peer"
cert not-yet-valid "peer.axiom.test" ca 20240301000000Z $until "$peer"
cert unknown-issuer "peer.axiom.test" other-ca $from $until "$peer"
# A leaf signed by `valid`, which is not a CA: only basicConstraints
# stops it.
cert not-a-ca "peer.axiom.test" valid $from $until "$peer"

# M27: an RSA chain (PKCS#1 v1.5 with SHA-256), a P-384 chain (SHA-384),
# and a deep chain that mixes them: a P-256 leaf under a P-384
# intermediate under two RSA intermediates under the RSA root.
key rsa-ca rsa:4096
key rsa-intermediate rsa:2048
key rsa-valid rsa:2048
key p384-ca P-384
key p384-valid P-384
key deep-rsa-1 rsa:2048
key deep-rsa-2 rsa:3072
key deep-p384 P-384
key deep-valid
# `rsa-2049.key` (a modulus of 8n + 1 bits, for RSA-PSS's shorter
# encoding; tests only) was made once with the `rsa` crate, since OpenSSL
# rounds 2,049 bits down to 2,048. `--all` keeps it.
cert rsa-ca "Axiom test RSA CA" self $from $until "$ca"
cert rsa-intermediate "Axiom test RSA intermediate" rsa-ca $from $until "$sub_ca"
cert rsa-valid "peer.axiom.test" rsa-intermediate $from $until "$rsa_peer"
cert p384-ca "Axiom test P-384 CA" self $from $until "$ca" sha384
cert p384-valid "peer.axiom.test" p384-ca $from $until "$peer" sha384
cert deep-rsa-1 "Axiom test deep 1" rsa-ca $from $until "$sub_ca"
cert deep-rsa-2 "Axiom test deep 2" deep-rsa-1 $from $until "$sub_ca" sha384
cert deep-p384 "Axiom test deep 3" deep-rsa-2 $from $until "$sub_ca" sha384
cert deep-valid "peer.axiom.test" deep-p384 $from $until "$peer" sha384

# Only certificates are kept for the CAs that sign nothing at run time.
rm -f other-ca.key
# The guest's trust anchors (`/disk/etc/anchors`): the three roots.
(cd ../../.. && cargo run -q -p netpeer -- --write-anchors tools/netpeer/certs/anchors)
echo "made: $(ls ./*.der anchors | tr '\n' ' ')"
