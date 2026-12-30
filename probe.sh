#!/bin/bash
# Boots the 16-CPU guest of the topology test over and over for 15 minutes,
# three at once, each variant in turn on the same machine.
set -u
mkdir -p out
exec > >(tee out/summary.txt) 2>&1
uname -r; grep -m1 'model name' /proc/cpuinfo; grep -m1 microcode /proc/cpuinfo; nproc
sudo dmesg | grep -iE 'hyper-v|kvm|vmx' | head -20
grep . /sys/module/kvm_intel/parameters/* 2>/dev/null
echo 1 | sudo tee /sys/module/kvm_intel/parameters/dump_invalid_vmcs
end=$((SECONDS + 900))
worker() {
    local w=$1 i=$1 v log rc e
    while ((SECONDS < end)); do
        case $((i % 4)) in
        0) v=both; e=() ;;
        1) v=no-deadline; e=(NO_DEADLINE=1) ;;
        2) v=no-strings; e=(NO_STRINGS=1) ;;
        3) v=neither; e=(NO_DEADLINE=1 NO_STRINGS=1) ;;
        esac
        log=out/$w-$i.log
        env ${e[@]+"${e[@]}"} timeout 90 target/release/omega-vmm \
            --kernel build/vmlinuz --initramfs build/guest.cpio \
            --cmdline "console=ttyS0 panic=-1 iommu.strict=1 run=true" --no-reboot \
            --cpus sockets=2,dies=2,cores=2,threads=2 \
            --numa cpus=0-7,memory=512M,distances=10:31 \
            --numa cpus=8-15,memory=512M,distances=31:10 \
            </dev/null >"$log" 2>&1
        rc=$?
        if grep -q FailEntry "$log"; then
            echo "RESULT $v failentry $w-$i"
        elif ((rc == 0)) && grep -q 'e2e: exit 0\|Power down' "$log"; then
            echo "RESULT $v ok"; rm "$log"
        else
            echo "RESULT $v other-$rc $w-$i"
        fi
        i=$((i + 1))
    done
}
for w in 0 1 2; do worker "$w" & done
wait $(jobs -p)
sudo dmesg > out/dmesg.txt
echo "== totals"; grep ^RESULT out/summary.txt | awk '{print $2, $3}' | sort | uniq -c
echo "== first dump"; grep -m1 -A75 'VMCS\|vmwrite\|invalid' out/dmesg.txt || true
ls out | grep -v 'summary\|dmesg' | head -3 | while read -r f; do echo "== $f"; tail -5 "out/$f"; done
