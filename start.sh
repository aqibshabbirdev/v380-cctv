#!/bin/bash
# Restart the V380 systemd user services (use after rebuilding the binary).
# For first-time setup and auto-start on boot, see README.md and deploy/.
systemctl --user restart v380.service v380-tracker.service
sleep 5
systemctl --user is-active v380.service v380-tracker.service
echo "Live view: http://localhost:8089/"
echo "(Remote access over Tailscale: http://<your-tailscale-ip>:8089/)"
