#!/bin/sh
set -eu
cd "$(dirname "$0")"
umask 077
mountpoint -q /data || { echo "未挂载 /data，停止启动" >&2; exit 1; }
if [ ! -d /data/seaweedfs ]; then install -d -m 0700 -o 1000 -g 1000 /data/seaweedfs; fi
if [ ! -d secrets ]; then
  [ ! -e /data/seaweedfs/filerldb2 ] || { echo "已有数据，请先恢复密钥" >&2; exit 1; }
  mkdir secrets
  reader=$(openssl rand -hex 20)
  writer=$(openssl rand -hex 20)
  reader_id=$(openssl rand -hex 10)
  writer_id=$(openssl rand -hex 10)
  cat >secrets/s3.json <<EOF
{"identities":[
  {"name":"gateway","credentials":[{"accessKey":"$reader_id","secretKey":"$reader"}],"actions":["Read:cocos-preview"]},
  {"name":"builder","credentials":[{"accessKey":"$writer_id","secretKey":"$writer"}],"actions":["Read:cocos-preview","List:cocos-preview","Write:cocos-preview"]}
]}
EOF
  cat >secrets/gateway.json <<EOF
{"store":{"endpoint":"http://seaweedfs:8333","bucket":"cocos-preview","accessKey":"$reader_id","secretKey":"$reader"},"publicOrigin":"http://192.168.2.15:43148","builder":null}
EOF
  cat >secrets/builder.json <<EOF
{"endpoint":"http://127.0.0.1:18333","bucket":"cocos-preview","accessKey":"$writer_id","secretKey":"$writer"}
EOF
  chown 1000:1000 secrets/s3.json
  chown 65532:65532 secrets/gateway.json
  chmod 0400 secrets/*.json
fi
for f in builder s3 gateway; do test -s "secrets/$f.json"; done
docker compose up -d --wait --wait-timeout 90 seaweedfs
if [ ! -e secrets/.bucket ]; then
  printf 's3.bucket.create -name=cocos-preview\n' | docker compose exec -T seaweedfs weed shell -master=127.0.0.1:9333
  printf 's3.bucket.list\n' | docker compose exec -T seaweedfs weed shell -master=127.0.0.1:9333 2>&1 | grep -F cocos-preview
  touch secrets/.bucket
fi
if [ -x preview-gateway ]; then
  docker compose build gateway
  docker compose up -d --wait --wait-timeout 90
fi
