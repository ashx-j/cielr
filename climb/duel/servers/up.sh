#!/bin/bash
# Starts the servers of the duel in the sandbox, `up.sh down` ends them. Everything is named duel-*.
set -e
cd "$(dirname "$0")"
docker ps -aq --filter name=^duel- | xargs -r docker rm -f > /dev/null
[ -f run/node.pid ] && kill $(cat run/node.pid) 2> /dev/null || true
[ "$1" = down ] && exit
mkdir -p run/duel; cd run/duel
if [ ! -f cert.pem ]; then
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 -keyout ca-key.pem -out ca.pem -subj "/CN=duel test CA" 2> /dev/null
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout key.pem -out req.pem -subj "/CN=localhost" 2> /dev/null
  openssl x509 -req -in req.pem -CA ca.pem -CAkey ca-key.pem -CAcreateserial -days 20 -out leaf.pem 2> /dev/null \
    -extfile <(echo "subjectAltName=DNS:localhost,DNS:duel.test,DNS:*.duel.test,IP:127.0.0.1,IP:::1,IP:10.231.0.1")
  cat leaf.pem ca.pem > cert.pem; cat cert.pem key.pem > both.pem; chmod 644 *.pem
  printf 'tester:%s\n' "$(openssl passwd -apr1 'p@ss:word')" > passwd
fi
cp ../../{nginx.conf,Caddyfile,haproxy.cfg,envoy.yaml,squid.conf} .; chmod 755 .; chmod 644 nginx.conf Caddyfile haproxy.cfg envoy.yaml squid.conf passwd
node=$(which node)
setsid nohup $node ../../origin.js 18400 > ../node.log 2>&1 < /dev/null & a=$!
setsid nohup $node ../../origin.js 18401 cert.pem key.pem > ../nodes.log 2>&1 < /dev/null & b=$!
KEEP=1000 setsid nohup $node ../../origin.js 18402 cert.pem key.pem > ../nodek.log 2>&1 < /dev/null & c=$!
echo $a $b $c > ../node.pid
run() { name=$1; shift; docker run -d --name duel-$name --network host -v "$PWD:/duel:ro" "$@" > /dev/null; }
run nginx nginx:alpine nginx -c /duel/nginx.conf -g 'daemon off;'
run caddy caddy:alpine caddy run --config /duel/Caddyfile
run haproxy haproxy:alpine haproxy -f /duel/haproxy.cfg
run envoy --user root envoyproxy/envoy:distroless-v1.35-latest -c /duel/envoy.yaml --base-id 77
run squid --entrypoint squid ubuntu/squid:latest -N -f /duel/squid.conf
sleep 4
docker ps -a --filter name=^duel- --format '{{.Names}} {{.Status}}'
