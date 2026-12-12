#!/bin/bash
hardware_port=""
if [ -f .original_dns_port.txt ]; then
    hardware_port=$(cat .original_dns_port.txt)
fi

if [ -z "$hardware_port" ]; then
    nic=$(route -n get default | grep "interface" | awk '{print $2}')
    hardware_port=$(networksetup -listnetworkserviceorder | awk -v dev="$nic" '
        /^\([0-9]+\) /{port=$0; sub(/^\([0-9]+\) /, "", port)} 
        /\(Hardware Port:/{interface=$NF;sub(/\)/, "", interface); if (interface == dev) {print port; exit}}
    ')
fi

if [ -f .original_dns.txt ] && [ -n "$hardware_port" ]; then
    original_dns=$(cat .original_dns.txt)
    networksetup -setdnsservers "$hardware_port" $original_dns
fi

rm -rf .original_dns.txt .original_dns_port.txt
