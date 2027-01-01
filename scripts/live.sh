#!/usr/bin/env bash
# Disposable fixtures only. The live tests perform writes and require these
# exact engine versions, schema, credentials and (for timestamps) client TZ.
set -euo pipefail
cd "$(dirname "$0")/.."

die() { echo "$*" >&2; exit 1; }
usage="usage: scripts/live.sh postgres|oracle|sqlserver"
[[ $# == 1 ]] || die "$usage"
engine=$1
case "$engine" in
    postgres)
        image=postgres:16@sha256:8c56a5f8982cf54400049fdfa1887ac6c3894f9a3c2e1c96646a69a7b9751084
        db_port=5432
        options=(-e POSTGRES_PASSWORD=smoke)
        int=int
        text=text
        ;;
    oracle)
        [[ ${DB_MCP_ACCEPT_ORACLE_LICENSE:-} == yes ]] ||
            die "Review the Oracle Free Use Terms (https://www.oracle.com/downloads/licenses/oracle-free-license.html) before setting DB_MCP_ACCEPT_ORACLE_LICENSE=yes"
        image=gvenzl/oracle-free:23-slim@sha256:48a3d9db7fa7c2a2fdbdf5fff7502c93e807349a2d625718fe61668cc3daa844
        db_port=1521
        options=(-e ORACLE_PASSWORD=smoke -e APP_USER=smoke -e APP_USER_PASSWORD=smoke)
        int=NUMBER
        text='VARCHAR2(100)'
        ;;
    sqlserver)
        [[ ${DB_MCP_ACCEPT_MSSQL_EULA:-} == yes ]] ||
            die "Review the SQL Server Developer EULA (https://go.microsoft.com/fwlink/?linkid=857698) before setting DB_MCP_ACCEPT_MSSQL_EULA=yes"
        image=mcr.microsoft.com/mssql/server:2019-CU32-GDR14-ubuntu-20.04@sha256:e3c2c8911e8f28802fc739927755be889bb28576442a639275f2cf6c4a3dce5e
        db_port=1433
        options=(-e ACCEPT_EULA=Y -e MSSQL_PID=Developer -e 'MSSQL_SA_PASSWORD=Smoke!Passw0rd')
        int=int
        text='NVARCHAR(100)'
        ;;
    *) die "$usage" ;;
esac

# Never mistake a port on a remote daemon for a port on this machine.
[[ ${DOCKER_HOST:-unix://} == unix://* ]] || die "Local Docker required"
endpoint=$(docker context inspect --format '{{.Endpoints.docker.Host}}')
[[ $endpoint == unix://* ]] || die "Local Docker required"
platform=$(docker version --format '{{.Server.Os}}/{{.Server.Arch}}')
case "$platform" in
    linux/amd64) ;;
    linux/arm64)
        [[ $engine != sqlserver ]] || die "SQL Server 2019 requires native Linux AMD64 Docker"
        ;;
    *) die "Unsupported Docker platform: $platform" ;;
esac

# Compile before using memory for Oracle. Cargo locates the binaries even with
# a custom target directory. No broad --ignored invocation (login Keychain).
cargo build --locked --features smoke --bins
cargo test --locked --lib --no-run
token=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
[[ $token =~ ^[0-9a-f]{32}$ ]] || die "Unable to generate fixture token"
container=
cleanup() {
    if [[ -n $container ]]; then
        docker rm -fv "$container" >/dev/null
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP
container=$(docker run -d --rm --platform "$platform" -p "127.0.0.1::$db_port" "${options[@]}" "$image")
binding=$(docker port "$container" "$db_port/tcp")
[[ $binding =~ ^127\.0\.0\.1:([0-9]+)$ ]] || die "Unexpected Docker port binding"
port=${BASH_REMATCH[1]}

sqlcmd() {
    docker exec -i "$container" /opt/mssql-tools18/bin/sqlcmd \
        -C -S localhost -U sa -P 'Smoke!Passw0rd' -b -l 3 "$@"
}
ready() {
    case "$engine" in
        postgres) docker exec "$container" pg_isready -h 127.0.0.1 -U postgres ;;
        oracle) docker exec "$container" healthcheck.sh && docker logs "$container" 2>&1 | grep -F 'DATABASE IS READY TO USE!' ;;
        sqlserver) sqlcmd -Q 'SELECT 1' ;;
    esac
}
deadline=$((SECONDS + 420))
until ready >/dev/null 2>&1; do
    if (( SECONDS >= deadline )) || [[ $(docker inspect -f '{{.State.Running}}' "$container") != true ]]; then
        docker logs --tail 40 "$container" >&2 || true
        die "$engine failed to start"
    fi
    sleep 3
done

fixture="
CREATE TABLE widgets (id $int PRIMARY KEY, name $text);
CREATE TABLE gadgets (id $int PRIMARY KEY, widget_id $int REFERENCES widgets(id), label $text UNIQUE);
CREATE INDEX gadgets_widget_idx ON gadgets (widget_id);
INSERT INTO widgets VALUES (1, 'one');
INSERT INTO widgets VALUES (2, 'two');
INSERT INTO gadgets VALUES (0, 1, '$token');"

case "$engine" in
    postgres)
        docker exec -i "$container" psql -X -U postgres -v ON_ERROR_STOP=1 <<<"$fixture"
        export DB_MCP_TEST_PG_DSN="postgres://postgres:smoke@127.0.0.1:$port/postgres"
        module=db::postgres::
        ;;
    oracle)
        docker exec -i "$container" sqlplus -L -s smoke/smoke@//localhost/FREEPDB1 <<SQL
WHENEVER OSERROR EXIT FAILURE
WHENEVER SQLERROR EXIT FAILURE
$fixture
COMMIT;
EXIT
SQL
        export DB_MCP_TEST_ORACLE_DSN="oracle://smoke:smoke@127.0.0.1:$port/FREEPDB1"
        module=db::oracle::
        ;;
    sqlserver)
        sqlcmd -Q "$fixture"
        export DB_MCP_TEST_MSSQL_DSN="sqlserver://sa:Smoke!Passw0rd@127.0.0.1:$port?database=master"
        module=db::mssql::
        ;;
esac

# Smoke checks the per-container token before any write. Run the adapter's
# ignored tests only after confirming the loopback port reaches this fixture.
cargo run --locked --features smoke --bin smoke -- "$engine" "$port" "$token"
TZ=America/New_York cargo test --locked --lib "$module" -- --ignored --test-threads=1
