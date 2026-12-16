#!/bin/bash
# CI mount test: rust mkfs -> kernel module mounts -> rust fscks.
# set -x so a hang shows the exact command; timeouts bound each step;
# the EXIT trap dumps dmesg + mount state for post-mortem.
set -ex

dump() {
    echo "=== dmesg tail ==="
    dmesg | tail -n 60 || true
    echo "=== rage mounts ==="
    mount | grep rage || true
    echo "=== test dir ==="
    ls -la /mnt/ragetest 2>/dev/null || true
}
trap dump EXIT

cargo build --release

timeout -k 5 60 ./target/release/rage format /tmp/rage.img 64
sudo timeout -k 5 60 insmod kernel/ragefs.ko
dmesg | tail -n 3

LOOP=$(sudo losetup -f --show /tmp/rage.img)
echo "loop: $LOOP"
sudo mkdir -p /mnt/ragetest
sudo timeout -k 5 60 mount -t ragefs "$LOOP" /mnt/ragetest
echo "=== mounted ==="
mount | grep rage

echo "hello from the kernel module" | sudo timeout -k 5 30 tee /mnt/ragetest/hello.txt
grep -q "hello from the kernel module" /mnt/ragetest/hello.txt

sudo timeout -k 5 30 mkdir /mnt/ragetest/sub
echo "nested" | sudo timeout -k 5 30 tee /mnt/ragetest/sub/nested.txt
test -f /mnt/ragetest/sub/nested.txt
grep -q nested /mnt/ragetest/sub/nested.txt

timeout -k 5 30 mv /mnt/ragetest/hello.txt /mnt/ragetest/renamed.txt
test -f /mnt/ragetest/renamed.txt
test ! -f /mnt/ragetest/hello.txt

timeout -k 5 30 sh -c ': > /mnt/ragetest/renamed.txt'
timeout -k 5 30 rm /mnt/ragetest/renamed.txt
timeout -k 5 30 rm /mnt/ragetest/sub/nested.txt
timeout -k 5 30 rmdir /mnt/ragetest/sub
ls -la /mnt/ragetest

sudo timeout -k 5 60 umount /mnt/ragetest
sudo timeout -k 5 30 losetup -d "$LOOP"
sudo timeout -k 5 60 rmmod ragefs

./target/release/rage check /tmp/rage.img
echo "kernel module round-trip OK"
