"""Prints the public pages of the duel as the JSON that public.py reads."""

import json

TWICE = """
anthropic-api https://api.anthropic.com/
openai-api https://api.openai.com/
chatgpt https://chatgpt.com/
openai-auth https://auth.openai.com/
claude https://claude.ai/
cloudflare https://www.cloudflare.com/robots.txt
cloudflare-dns https://one.one.one.one/
cloudflare-cdnjs https://cdnjs.cloudflare.com/ajax/libs/jquery/3.7.1/jquery.min.js
fastly https://www.fastly.com/robots.txt
fastly-python https://www.python.org/robots.txt
fastly-pypi https://pypi.org/simple/six/
fastly-crates https://index.crates.io/se/rd/serde
akamai https://www.akamai.com/robots.txt
akamai-apple https://www.apple.com/robots.txt
google https://www.google.com/robots.txt
google-storage https://storage.googleapis.com/
google-dl https://dl.google.com/linux/linux_signing_key.pub
google-204 https://connectivitycheck.gstatic.com/generate_204
aws-cloudfront https://aws.amazon.com/robots.txt
aws-s3 https://s3.amazonaws.com/
aws-s3-region https://s3.eu-central-1.amazonaws.com/
aws-checkip https://checkip.amazonaws.com/
azure https://azure.microsoft.com/robots.txt
azure-learn https://learn.microsoft.com/robots.txt
azure-blob https://azure.blob.core.windows.net/
nginx https://nginx.org/robots.txt
nginx-plain http://nginx.org/en/docs/http/ngx_http_core_module.html
openresty https://openresty.org/en/
apache https://httpd.apache.org/
apache-debian https://www.debian.org/
apache-gnu https://www.gnu.org/robots.txt
apache-plain http://www.apache.org/licenses/LICENSE-2.0.txt
caddy https://caddyserver.com/
iis https://www.iis.net/
haproxy https://www.haproxy.org/
haproxy-codeberg https://codeberg.org/robots.txt
node https://nodejs.org/robots.txt
node-npm https://registry.npmjs.org/is-number
heroku https://www.heroku.com/robots.txt
vercel https://vercel.com/robots.txt
netlify https://www.netlify.com/robots.txt
fly https://fly.io/robots.txt
github https://github.com/robots.txt
github-api https://api.github.com/
github-raw https://raw.githubusercontent.com/git/git/master/COPYING
gitlab https://gitlab.com/robots.txt
wikipedia https://en.wikipedia.org/robots.txt
kernel https://www.kernel.org/robots.txt
openbsd https://www.openbsd.org/robots.txt
lighttpd https://www.lighttpd.net/
litespeed https://www.litespeedtech.com/robots.txt
h2o https://h2o.examp1e.net/
envoy-lyft https://www.lyft.com/robots.txt
letsencrypt https://letsencrypt.org/robots.txt
alibaba https://www.alibaba.com/robots.txt
facebook https://www.facebook.com/robots.txt
x https://x.com/robots.txt
cern-plain http://info.cern.ch/
example https://example.com/
ietf https://www.ietf.org/robots.txt
sourcehut https://sr.ht/robots.txt
ipv6-only https://ipv6.google.com/robots.txt
ipv6-only-2 https://loopsofzen.uk/
redirect-plain http://wikipedia.org/
redirect https://google.com/
tls12-badssl https://tls-v1-2.badssl.com:1012/
badssl-sha256 https://sha256.badssl.com/
badssl-ecc256 https://ecc256.badssl.com/
badssl-ecc384 https://ecc384.badssl.com/
badssl-rsa8192 https://rsa8192.badssl.com/
badssl-1000-sans https://1000-sans.badssl.com/
badssl-10000-sans https://10000-sans.badssl.com/
badssl-expired https://expired.badssl.com/
badssl-wrong-host https://wrong.host.badssl.com/
badssl-self-signed https://self-signed.badssl.com/
badssl-untrusted-root https://untrusted-root.badssl.com/
badssl-revoked https://revoked.badssl.com/
badssl-incomplete-chain https://incomplete-chain.badssl.com/
badssl-no-common-name https://no-common-name.badssl.com/
badssl-dh1024 https://dh1024.badssl.com/
badssl-dh2048 https://dh2048.badssl.com/
badssl-static-rsa https://static-rsa.badssl.com/
badssl-cbc https://cbc.badssl.com/
badssl-3des https://3des.badssl.com/
badssl-rc4 https://rc4.badssl.com/
badssl-null https://null.badssl.com/
badssl-tls10 https://tls-v1-0.badssl.com:1010/
badssl-tls11 https://tls-v1-1.badssl.com:1011/
badssl-client-cert https://client-cert-missing.badssl.com/
badssl-long-name https://long-extended-subdomain-name-containing-many-letters-and-dashes.badssl.com/
"""

hosts = [dict(zip(("name", "urls"), (name, [url, url]))) for name, url in map(str.split, TWICE.split("\n")[1:-1])]
hosts += [
    {"name": "head", "urls": ["https://www.rust-lang.org/", "https://www.rust-lang.org/"], "method": "HEAD"},
    {"name": "head-size", "urls": ["https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.6.tar.xz"] * 2, "method": "HEAD"},
    {"name": "304", "urls": ["https://www.w3.org/TR/PNG/iso_8859-1.txt"] * 2,
     "headers": [["if-modified-since", "Fri, 25 Dec 2026 00:00:00 GMT"]]},
    {"name": "trailers", "urls": ["https://httpbingo.org/trailers?check=done", "https://httpbingo.org/get"]},
    {"name": "large-chunked", "urls": ["https://httpbin.org/stream/100", "https://httpbin.org/status/204"]},
    {"name": "large-headers", "urls": ["https://postman-echo.com/response-headers?big=" + "x" * 6000,
                                       "https://postman-echo.com/get"]},
]
print(json.dumps(hosts))
