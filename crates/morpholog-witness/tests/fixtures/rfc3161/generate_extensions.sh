#!/usr/bin/env bash
# Regenerate the tokens that carry extensions, which `openssl ts` cannot
# write: their content is assembled here and signed as CMS. Both state a
# time accurate to 1 s, 500 ms and 100 us and name their authority.
# extension_plain.tsr carries qcStatements, not critical, as European
# qualified authorities do; extension_critical.tsr an unknown critical one.
# Run from this directory; extensions_ca.pem anchors both.
set -euo pipefail
dates=(-not_before 20260101000000Z -not_after 20500101000000Z)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
openssl ecparam -name prime256v1 -genkey -noout -out "$work/ca.key"
openssl req -x509 -new -key "$work/ca.key" -sha256 "${dates[@]}" \
    -subj "/CN=Morpholog test extensions CA" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign" \
    -out extensions_ca.pem
openssl ecparam -name prime256v1 -genkey -noout -out "$work/tsa.key"
openssl req -new -key "$work/tsa.key" -subj "/CN=Morpholog test extensions TSA" -out "$work/tsa.csr"
printf '%s\n' \
    "basicConstraints=critical,CA:FALSE" \
    "keyUsage=critical,digitalSignature" \
    "extendedKeyUsage=critical,timeStamping" > "$work/tsa.ext"
openssl x509 -req -in "$work/tsa.csr" -CA extensions_ca.pem -CAkey "$work/ca.key" \
    -CAcreateserial -CAserial "$work/ca.srl" -sha256 "${dates[@]}" -extfile "$work/tsa.ext" -out "$work/tsa.pem"
imprint=$(openssl dgst -sha256 -r genesis_payload.bin | cut -d' ' -f1)
for kind in plain critical; do
    cat > "$work/tst.cnf" <<CNF
asn1 = SEQUENCE:tst
[ tst ]
version = INTEGER:1
policy = OID:1.2.3.4.1
imprint = SEQUENCE:imprint
serial = INTEGER:1
time = GENERALIZEDTIME:20261223120000Z
accuracy = SEQUENCE:accuracy
tsa = EXPLICIT:0,EXPLICIT:4,SEQUENCE:name
extensions = IMPLICIT:1,SEQUENCE:extensions
[ imprint ]
algorithm = SEQUENCE:sha256
digest = FORMAT:HEX,OCTETSTRING:$imprint
[ sha256 ]
oid = OID:2.16.840.1.101.3.4.2.1
[ accuracy ]
seconds = INTEGER:1
millis = IMPLICIT:0,INTEGER:500
micros = IMPLICIT:1,INTEGER:100
[ name ]
rdn = SET:rdn
[ rdn ]
cn = SEQUENCE:cn
[ cn ]
oid = OID:2.5.4.3
value = UTF8String:Morpholog test extensions TSA
[ extensions ]
one = SEQUENCE:$kind
[ plain ]
oid = OID:1.3.6.1.5.5.7.1.3
value = FORMAT:HEX,OCTETSTRING:3000
[ critical ]
oid = OID:1.2.3.4.5
critical = BOOLEAN:TRUE
value = FORMAT:HEX,OCTETSTRING:3000
CNF
    openssl asn1parse -genconf "$work/tst.cnf" -noout -out "$work/tst.der"
    openssl cms -sign -cades -binary -nodetach -nosmimecap -md sha256 \
        -econtent_type 1.2.840.113549.1.9.16.1.4 -in "$work/tst.der" \
        -signer "$work/tsa.pem" -inkey "$work/tsa.key" -outform DER -out "$work/token.der"
    # TimeStampResp: a granted status, then the token.
    python3 - "$work/token.der" "extension_$kind.tsr" <<'PY'
import sys
body = bytes.fromhex("3003020100") + open(sys.argv[1], "rb").read()
open(sys.argv[2], "wb").write(b"\x30\x82" + len(body).to_bytes(2, "big") + body)
PY
done
