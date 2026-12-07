#!/usr/bin/env bash
# Checks the Docker image for things tests/api.rs can't: container restarts and data files
# removed by DELETE. Usage: tests/e2e.sh [IMAGE]
set -euo pipefail

image=${1:-isbd-mimuw-db:latest}
container=isbd-e2e-$$
volume=$container-data
csv_dir=$(mktemp -d)
failed=0

remove_test_resources() {
    docker rm -f "$container" >/dev/null 2>&1 || true
    docker volume rm "$volume" >/dev/null 2>&1 || true
    rm -rf "$csv_dir"
}
trap remove_test_resources EXIT

# the host port can change after a restart
await_server() {
    local port
    port=$(docker port "$container" 8080/tcp | head -n 1)
    base_url="http://${port}"
    for _ in $(seq 1 100); do
        if curl -sf "$base_url/system/info" >/dev/null; then
            return
        fi
        sleep 0.1
    done
    echo "The server did not start. Container log:"
    docker logs "$container"
    exit 1
}

# call METHOD PATH [JSON] -> $http_status, $reply
call() {
    local output
    output=$(curl -s -X "$1" -H 'Content-Type: application/json' ${3:+--data "$3"} \
        -w '\n%{http_code}' "$base_url$2")
    http_status=${output##*$'\n'}
    reply=${output%$'\n'*}
}

# sets $query_id and $query_status
submit_and_wait() {
    call POST /query "{\"queryDefinition\": $1}"
    if [[ $http_status != 200 ]]; then
        echo "The query was rejected ($http_status): $reply"
        exit 1
    fi
    query_id=${reply//\"/}
    for _ in $(seq 1 200); do
        call GET "/query/$query_id"
        query_status=$(sed -E 's/.*"status":"([A-Z]+)".*/\1/' <<<"$reply")
        if [[ $query_status == COMPLETED || $query_status == FAILED ]]; then
            return
        fi
        sleep 0.05
    done
    echo "Query $query_id did not finish"
    exit 1
}

select_cities() {
    submit_and_wait '{"tableName": "cities"}'
    call GET "/result/$query_id"
    printf '%s' "$reply"
}

data_file_count() {
    docker exec "$container" sh -c 'ls -A /var/lib/isbd/files | wc -l' | tr -d '[:space:]'
}

# verify DESCRIPTION EXPECTED ACTUAL
verify() {
    if [[ $2 == "$3" ]]; then
        echo "pass  $1"
    else
        echo "FAIL  $1"
        echo "        expected: $2"
        echo "        got:      $3"
        failed=$((failed + 1))
    fi
}

restart_container() {
    docker stop "$container" >/dev/null
    verify "the server exits cleanly on SIGTERM" 0 \
        "$(docker inspect -f '{{.State.ExitCode}}' "$container")"
    docker start "$container" >/dev/null
    await_server
}

printf 'id,city\n1,Kraków\n2,"Gdańsk, Pomorze"\n3,Łódź\n' >"$csv_dir/cities.csv"
chmod 755 "$csv_dir"
chmod 644 "$csv_dir/cities.csv"
docker run -d --name "$container" -p 127.0.0.1::8080 \
    -v "$volume:/var/lib/isbd" -v "$csv_dir:/data:ro" "$image" >/dev/null
await_server

echo "1. Data survive a restart"
call PUT /table '{"name": "cities", "columns": [
    {"name": "id", "type": "INT64"}, {"name": "city", "type": "VARCHAR"}]}'
verify "the table is created" 200 "$http_status"
table_id=${reply//\"/}
submit_and_wait '{"sourceFilepath": "/data/cities.csv", "destinationTableName": "cities",
    "doesCsvContainHeader": true}'
verify "COPY completes" COMPLETED "$query_status"
rows='[{"rowCount":3,"columns":[[1,2,3],["Kraków","Gdańsk, Pomorze","Łódź"]]}]'
verify "SELECT returns the CSV rows" "$rows" "$(select_cities)"

restart_container
call GET /tables
verify "the table is listed after the restart" \
    "[{\"tableId\":\"$table_id\",\"name\":\"cities\"}]" "$reply"
call GET /queries
verify "the query list starts empty after the restart" '[]' "$reply"
verify "SELECT returns the same rows after the restart" "$rows" "$(select_cities)"

echo "2. DELETE removes the data files"
verify "the table has one data file" 1 "$(data_file_count)"
call DELETE "/table/$table_id"
verify "DELETE succeeds" 200 "$http_status"
verify "the data file is removed from the volume" 0 "$(data_file_count)"
restart_container
call GET /tables
verify "the table stays deleted after a restart" '[]' "$reply"
verify "no data files come back after a restart" 0 "$(data_file_count)"

if ((failed > 0)); then
    echo "$failed check(s) failed"
    exit 1
fi
echo "All checks passed"
