#!/bin/sh
# Writes a verified backup of DATABASE_URL and deletes old ones.
#
#   DATABASE_URL=... deploy/backup.sh /var/backups/syncllm [KEEP_DAYS]
#
# The check restores the backup into a temporary database on the same server,
# so the role needs CREATEDB. A record that a user forgets stays in the older
# backups until they expire.
set -eu
umask 077

dir=${1:?usage: backup.sh DIRECTORY [KEEP_DAYS]}
keep=${2:-14}
: "${DATABASE_URL:?set DATABASE_URL}"
case $keep in '' | *[!0-9]*) echo "KEEP_DAYS must be a number" >&2; exit 2 ;; esac

mkdir -p "$dir"
stamp=$(date -u +%Y%m%dT%H%M%SZ)
part=$dir/syncllm-$stamp.partial
file=$dir/syncllm-$stamp.dump
check=syncllm_restore_check_$$

base=${DATABASE_URL%%\?*}
query=${DATABASE_URL#"$base"}
check_url=${base%/*}/$check$query

cleanup() {
    rm -f "$part"
    psql -qX "$DATABASE_URL" -c "drop database if exists $check with (force)" >/dev/null 2>&1 || true
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

pg_dump --format=custom --no-owner --file="$part" "$DATABASE_URL"

psql -qX -v ON_ERROR_STOP=1 "$DATABASE_URL" -c "create database $check template template0"
pg_restore --exit-on-error --no-owner --dbname="$check_url" "$part"
psql -qXAt -v ON_ERROR_STOP=1 "$check_url" -c "
    select 'verified: ' || (select count(*) from projects) || ' projects, '
        || (select count(*) from memories) || ' records, '
        || (select count(*) from config_revisions) || ' configuration revisions'"

mv "$part" "$file"
echo "$file"
# Old backups go away only after a new one is good.
find "$dir" -name 'syncllm-*.dump' -type f -mtime +"$keep" -delete
