echo "bench-begin"; i=0; while [ $i -lt 10000 ]; do i=$((i+1)); done; head -c 524288 /dev/zero | sha256sum | cut -c1-16; echo "bench-end-$((6*7))"
