#!/usr/bin/env bash
# Makes the test PKI that netpeer serves (M25, ADR 0029): P-256 keys and
# certificates in DER. Key generation is random, so this runs only to
# replace them deliberately, never in CI; the results are committed.
# Every private key here is public and test-only.
#
# Validity windows sit around the tests' pinned date, 2024-02-29; the
# valid certificates also cover today, for the interactive smoke test.
#
# Usage: tools/netpeer/certs/make.sh   (needs OpenSSL 3.4 or later)
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# PKCS#8 DER: what rustls takes.
key() {
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$work/$1.pem"
    openssl pkcs8 -topk8 -nocrypt -in "$work/$1.pem" -outform DER -out "$1.key"
}

# cert NAME SUBJECT-CN ISSUER NOT-BEFORE NOT-AFTER EXTENSIONS
cert() {
    local name=$1 cn=$2 issuer=$3 from=$4 until=$5 extensions=$6
    printf '%b\n' "$extensions" >"$work/$name.ext"
    openssl req -new -key "$name.key" -keyform DER -subj "/CN=$cn" -out "$work/$name.csr"
    local signer=(-CA "$issuer.der" -CAform DER -CAkey "$issuer.key" -CAkeyform DER)
    if [[ "$issuer" == self ]]; then
        signer=(-key "$name.key" -keyform DER)
    fi
    openssl x509 -req -in "$work/$name.csr" "${signer[@]}" -sha256 \
        -not_before "$from" -not_after "$until" -set_serial "0x$(openssl rand -hex 8)" \
        -extfile "$work/$name.ext" -outform DER -out "$name.der"
}

ca='basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash'
leaf='basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid'
peer="$leaf\nsubjectAltName=DNS:peer.axiom.test,IP:10.0.2.2"

for name in ca intermediate other-ca valid via-intermediate wrong-name expired not-yet-valid unknown-issuer not-a-ca; do
    key "$name"
done
cert ca "Axiom test CA" self 20240101000000Z 20360101000000Z "$ca"
cert intermediate "Axiom test intermediate" ca 20240101000000Z 20360101000000Z "$ca\nauthorityKeyIdentifier=keyid"
cert other-ca "Another CA" self 20240101000000Z 20360101000000Z "$ca"
cert valid "peer.axiom.test" ca 20240101000000Z 20360101000000Z "$peer"
cert via-intermediate "peer.axiom.test" intermediate 20240101000000Z 20360101000000Z "$peer"
cert wrong-name "other.axiom.test" ca 20240101000000Z 20360101000000Z "$leaf\nsubjectAltName=DNS:other.axiom.test"
cert expired "peer.axiom.test" ca 20230101000000Z 20240228000000Z "$peer"
cert not-yet-valid "peer.axiom.test" ca 20240301000000Z 20360101000000Z "$peer"
cert unknown-issuer "peer.axiom.test" other-ca 20240101000000Z 20360101000000Z "$peer"
# A leaf signed by `valid`, which is not a CA: only basicConstraints
# stops it.
cert not-a-ca "peer.axiom.test" valid 20240101000000Z 20360101000000Z "$peer"
rm -f other-ca.key
# The guest's trust anchors (`/disk/etc/anchors`): `ca` alone.
(cd ../../.. && cargo run -q -p netpeer -- --write-anchors tools/netpeer/certs/anchors)
echo "made: $(ls *.der anchors | tr '\n' ' ')"
