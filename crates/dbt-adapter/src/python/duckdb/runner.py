"""Runs one dbt Python model in this interpreter, for dbt on DuckDB.

dbt starts this script and talks to it in JSON lines: requests on this process's stdout,
replies on its stdin. The model gets an in-memory DuckDB connection as its session. The
database of the project lives in the dbt process, so this script asks dbt for every read
and write of it, and the data moves in Parquet files.
"""

import importlib.util
import json
import os
import sys
import traceback


class Channel:
    """The JSON lines to and from dbt."""

    def __init__(self):
        # The protocol keeps the real stdout. What the model prints goes to stderr,
        # also when a native library writes to file descriptor 1.
        self._out = os.fdopen(os.dup(sys.stdout.fileno()), "wb")
        os.dup2(sys.stderr.fileno(), sys.stdout.fileno())
        sys.stdout = sys.stderr
        self._in = sys.stdin.buffer

    def send(self, message):
        self._out.write(json.dumps(message).encode("utf-8") + b"\n")
        self._out.flush()

    def receive(self):
        """The next message from dbt, or None when dbt closed the channel."""
        line = self._in.readline()
        return json.loads(line.decode("utf-8")) if line else None

    def call(self, request):
        self.send(request)
        reply = self.receive()
        if reply is None:
            raise RuntimeError("dbt closed the channel")
        if "error" in reply:
            raise RuntimeError(reply["error"])
        return reply


def quote_identifier(name):
    return '"' + name.replace('"', '""') + '"'


def quote_literal(value):
    return "'" + value.replace("'", "''") + "'"


class Target:
    """The `con` of the materialization macro's `materialize(df, con)`.

    The macro registers the model's result under a name, creates the table from that
    name, and unregisters it. Here the table is created by dbt, in the transaction of
    the materialization, so each of the three calls becomes a request to dbt.
    """

    def __init__(self, session, channel, directory):
        self._session = session
        self._channel = channel
        self._directory = directory
        self._files = 0

    def register(self, name, df):
        path = os.path.join(self._directory, "out_%d.parquet" % self._files)
        self._files += 1
        self._session.register(name, df)
        try:
            self._session.execute(
                "COPY (SELECT * FROM %s) TO %s (FORMAT parquet)"
                % (quote_identifier(name), quote_literal(path))
            )
        finally:
            self._session.unregister(name)
        self._channel.call({"op": "register", "name": name, "path": path})

    def execute(self, sql):
        self._channel.call({"op": "execute", "sql": sql})

    def unregister(self, name):
        self._channel.call({"op": "unregister", "name": name})


def expose_this(session, channel, this):
    """Makes `dbt.this` readable in the session, under the name that it renders to.

    An incremental model reads its own table, for example
    `session.sql(f"select max(id) from {dbt.this}")`. The table is in the database of
    dbt, so the session gets a view of a copy of it, in a database and a schema of the
    same names. The copy is the whole table.
    """
    path = channel.call({"op": "export", "relation": str(this)})["path"]
    database = quote_identifier(this.database)
    schema = database + "." + quote_identifier(this.schema)
    databases = session.execute("SELECT database_name FROM duckdb_databases()").fetchall()
    if (this.database,) not in databases:
        session.execute("ATTACH ':memory:' AS " + database)
    session.execute("CREATE SCHEMA IF NOT EXISTS " + schema)
    session.execute(
        "CREATE OR REPLACE VIEW %s.%s AS SELECT * FROM read_parquet(%s)"
        % (schema, quote_identifier(this.identifier), quote_literal(path))
    )


def run(job, duckdb, channel):
    """Loads the compiled model and runs it, as dbt-duckdb does in the dbt process:
    https://github.com/duckdb/dbt-duckdb/blob/67b43f1f86ef6b4252b184ebeb00b750a7e9a513/dbt/adapters/duckdb/environments/__init__.py#L259
    """
    session = duckdb.connect(":memory:")

    def load(relation):
        path = channel.call({"op": "export", "relation": relation})["path"]
        return session.read_parquet(path)

    spec = importlib.util.spec_from_file_location(job["identifier"], job["model"])
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)

    dbt = module.dbtObj(load)
    if dbt.is_incremental:
        expose_this(session, channel, dbt.this)
    df = module.model(dbt, session)
    module.materialize(df, Target(session, channel, job["directory"]))


def main():
    channel = Channel()
    try:
        import duckdb
    except ImportError:
        duckdb = None
    channel.send(
        {
            "executable": sys.executable,
            "python": list(sys.version_info[:3]),
            "packages": {"duckdb": getattr(duckdb, "__version__", None)},
        }
    )

    # dbt checks the report. It sends a job only when this interpreter can run one.
    job = channel.receive()
    if job is None:
        return
    try:
        run(job, duckdb, channel)
    except Exception:
        channel.send({"op": "failed", "traceback": traceback.format_exc()})
        sys.exit(1)
    channel.send({"op": "done"})


if __name__ == "__main__":
    main()
