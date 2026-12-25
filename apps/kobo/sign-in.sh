#!/usr/bin/env bash
# Signs the Kobo in to Jellyfin with Quick Connect and leaves the account where
# Aurelia looks for it. Waits for the Kobo if it is asleep.
set -euo pipefail
server=${1:-https://jellyfin.pupbrained.dev}
server=${server%/}
client='MediaBrowser Client="Aurelia for Kobo", Device="Kobo", DeviceId="aurelia-kobo", Version="0.1.0"'
kobo() {
  ssh -T -i "$HOME/.ssh/kobo_cobalt" -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=8 \
    "root@${KOBO_ADDRESS:-192.168.1.175}"
}

started=$(curl -fsS -X POST -H "Authorization: $client" "$server/QuickConnect/Initiate")
secret=$(jq -r .Secret <<< "$started")
echo "In Jellyfin, open Quick Connect from your profile and enter: $(jq -r .Code <<< "$started")"
until [ "$(curl -fsS -H "Authorization: $client" "$server/QuickConnect/Connect?secret=$secret" | jq -r .Authenticated)" = true ]; do
  sleep 2
done
account=$(jq -n --arg secret "$secret" '{Secret: $secret}' |
  curl -fsS -H "Authorization: $client" -H 'Content-Type: application/json' --data-binary @- \
    "$server/Users/AuthenticateWithQuickConnect")

echo "Approved. Wake the Kobo if it is asleep."
until {
  echo 'mkdir -p /mnt/onboard/.adds/cobalt/state/aurelia && cat > /mnt/onboard/.adds/cobalt/state/aurelia/account-v1 << "END" && sync'
  jq -r --arg server "$server" '$server, .AccessToken, .User.Id' <<< "$account"
  echo END
} | kobo 2> /dev/null; do
  sleep 5
done
echo "Signed in as $(jq -r .User.Name <<< "$account"). Open Aurelia on the Kobo."
