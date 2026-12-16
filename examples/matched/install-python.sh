#!/bin/sh
# Used only to prepare RWX's minimal Ubuntu base. Cached across trials.
set -eu
sudo apt-get update -qq
sudo apt-get install -y --no-install-recommends python3
