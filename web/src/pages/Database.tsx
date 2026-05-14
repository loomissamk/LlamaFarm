import { useState, useEffect, useCallback } from 'react';
import {
  Database,
  Table,
  ChevronDown,
  ChevronRight,
  Play,
  RefreshCw,
  AlertCircle,
  Loader2,
  BookOpen,
  Lock,
} from 'lucide-react';
import type { DbConnection, DbSchema, DbTableInfo, DbQueryResult } from '@/types/api';
import { getDbConnections, getDbSchema, runDbQuery } from '@/lib/api';

// ── Sub-components ────────────────────────────────────────────────────────────

function DriverBadge({ driver }: { driver: string }) {
  const colors: Record<string, string> = {
    sqlite: 'bg-blue-900 text-blue-200',
    postgres: 'bg-indigo-900 text-indigo-200',
    mysql: 'bg-orange-900 text-orange-200',
    mongodb: 'bg-green-900 text-green-200',
  };
  return (
    <span
      className={`text-xs px-1.5 py-0.5 rounded font-mono ${colors[driver] ?? 'bg-gray-700 text-gray-300'}`}
    >
      {driver}
    </span>
  );
}

function SchemaTree({
  schema,
  onClickTable,
}: {
  schema: DbSchema;
  onClickTable: (table: DbTableInfo) => void;
}) {
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});

  const toggle = (name: string) =>
    setExpanded((prev) => ({ ...prev, [name]: !prev[name] }));

  if (schema.tables.length === 0) {
    return (
      <p className="text-gray-500 text-sm px-3 py-2">No tables or collections found.</p>
    );
  }

  return (
    <div className="text-sm">
      {schema.tables.map((table) => (
        <div key={table.name}>
          <button
            className="w-full flex items-center gap-1.5 px-3 py-1.5 hover:bg-gray-800 text-left"
            onClick={() => toggle(table.name)}
          >
            {expanded[table.name] ? (
              <ChevronDown className="h-3.5 w-3.5 text-gray-500 flex-shrink-0" />
            ) : (
              <ChevronRight className="h-3.5 w-3.5 text-gray-500 flex-shrink-0" />
            )}
            <Table className="h-3.5 w-3.5 text-blue-400 flex-shrink-0" />
            <span
              className="text-gray-200 font-mono truncate cursor-pointer hover:text-blue-300"
              onClick={(e) => {
                e.stopPropagation();
                onClickTable(table);
              }}
            >
              {table.name}
            </span>
            <span className="ml-auto text-gray-600 text-xs">{table.kind}</span>
          </button>
          {expanded[table.name] && (
            <div className="ml-8 border-l border-gray-800 mb-1">
              {table.columns.map((col) => (
                <div
                  key={col.name}
                  className="flex items-baseline gap-2 px-3 py-0.5 text-xs"
                >
                  <span className="text-gray-300 font-mono">{col.name}</span>
                  <span className="text-gray-600 font-mono">{col.data_type}</span>
                </div>
              ))}
              {table.columns.length === 0 && (
                <span className="px-3 py-0.5 text-xs text-gray-600">no columns sampled</span>
              )}
            </div>
          )}
        </div>
      ))}
    </div>
  );
}

function ResultsTable({ result }: { result: DbQueryResult }) {
  if (result.row_count === 0) {
    return <p className="text-gray-500 text-sm p-4">Query returned no rows.</p>;
  }

  return (
    <div className="overflow-auto flex-1">
      {result.truncated && (
        <div className="text-xs text-yellow-400 bg-yellow-900/30 px-3 py-1 border-b border-yellow-800">
          Results truncated — showing {result.row_count} rows. Adjust LIMIT or max_rows.
        </div>
      )}
      <table className="w-full text-xs font-mono border-collapse">
        <thead className="sticky top-0 bg-gray-900 z-10">
          <tr>
            {result.columns.map((col) => (
              <th
                key={col}
                className="text-left px-3 py-2 text-gray-400 border-b border-gray-700 whitespace-nowrap font-semibold"
              >
                {col}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {result.rows.map((row, ri) => (
            <tr key={ri} className={ri % 2 === 0 ? 'bg-gray-950' : 'bg-gray-900'}>
              {row.map((cell, ci) => {
                const display =
                  cell === null
                    ? 'NULL'
                    : typeof cell === 'object'
                      ? JSON.stringify(cell)
                      : String(cell);
                const truncated = display.length > 300;
                return (
                  <td
                    key={ci}
                    className="px-3 py-1.5 text-gray-300 border-b border-gray-800 align-top max-w-xs"
                  >
                    <span
                      className={cell === null ? 'text-gray-600 italic' : ''}
                      title={truncated ? display : undefined}
                    >
                      {truncated ? display.slice(0, 300) + '…' : display}
                    </span>
                  </td>
                );
              })}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

// ── Main page ─────────────────────────────────────────────────────────────────

export default function DatabasePage() {
  const [connections, setConnections] = useState<DbConnection[]>([]);
  const [loadingConns, setLoadingConns] = useState(true);
  const [connsError, setConnsError] = useState<string | null>(null);

  const [activeConn, setActiveConn] = useState<string | null>(null);
  const [schema, setSchema] = useState<DbSchema | null>(null);
  const [loadingSchema, setLoadingSchema] = useState(false);
  const [schemaError, setSchemaError] = useState<string | null>(null);

  const [query, setQuery] = useState('');
  const [running, setRunning] = useState(false);
  const [result, setResult] = useState<DbQueryResult | null>(null);
  const [queryError, setQueryError] = useState<string | null>(null);

  // Load connections on mount
  useEffect(() => {
    getDbConnections()
      .then((r) => {
        setConnections(r.connections);
        const first = r.connections[0];
        if (first) {
          setActiveConn(first.name);
        }
      })
      .catch((e) => setConnsError(String(e)))
      .finally(() => setLoadingConns(false));
  }, []);

  // Load schema when active connection changes
  useEffect(() => {
    if (!activeConn) return;
    setSchema(null);
    setSchemaError(null);
    setLoadingSchema(true);
    getDbSchema(activeConn)
      .then(setSchema)
      .catch((e) => setSchemaError(String(e)))
      .finally(() => setLoadingSchema(false));
  }, [activeConn]);

  const handleRun = useCallback(async () => {
    if (!activeConn || !query.trim()) return;
    setRunning(true);
    setResult(null);
    setQueryError(null);
    try {
      const r = await runDbQuery(activeConn, query);
      setResult(r);
    } catch (e) {
      setQueryError(String(e));
    } finally {
      setRunning(false);
    }
  }, [activeConn, query]);

  const handleKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') {
      e.preventDefault();
      handleRun();
    }
  };

  const handleClickTable = (table: DbTableInfo) => {
    const conn = connections.find((c) => c.name === activeConn);
    if (!conn) return;
    if (conn.driver === 'mongodb') {
      setQuery(JSON.stringify({ collection: table.name, filter: {}, limit: 20 }, null, 2));
    } else {
      setQuery(`SELECT *\nFROM ${table.name}\nLIMIT 50;`);
    }
  };

  if (loadingConns) {
    return (
      <div className="flex items-center justify-center h-64 text-gray-400">
        <Loader2 className="h-6 w-6 animate-spin mr-2" />
        Loading connections…
      </div>
    );
  }

  if (connsError) {
    return (
      <div className="p-6 text-red-400 flex items-start gap-2">
        <AlertCircle className="h-5 w-5 flex-shrink-0 mt-0.5" />
        <div>
          <p className="font-medium">Failed to load database connections</p>
          <p className="text-sm text-red-300 mt-1">{connsError}</p>
        </div>
      </div>
    );
  }

  if (connections.length === 0) {
    return (
      <div className="p-8 max-w-lg">
        <div className="flex items-center gap-3 mb-4">
          <Database className="h-8 w-8 text-gray-500" />
          <h1 className="text-xl font-semibold text-white">Database Explorer</h1>
        </div>
        <p className="text-gray-400 mb-4">
          No database connections are configured. Add a{' '}
          <code className="text-blue-300 bg-gray-800 px-1 rounded">[[db_connections]]</code>{' '}
          section to your <code className="text-blue-300 bg-gray-800 px-1 rounded">config.toml</code>:
        </p>
        <pre className="bg-gray-900 border border-gray-700 rounded-lg p-4 text-sm text-gray-300 font-mono overflow-x-auto">
          {`[[db_connections]]
name = "arxiv"
driver = "mongodb"
uri = "mongodb://192.168.1.176:27017"
database = "ArXivDB"
read_only = true

[[db_connections]]
name = "local"
driver = "sqlite"
uri = "/path/to/database.db"
read_only = true`}
        </pre>
      </div>
    );
  }

  const activeCfg = connections.find((c) => c.name === activeConn);

  return (
    <div className="flex h-[calc(100vh-4rem)] overflow-hidden">
      {/* Left panel — connection + schema */}
      <div className="w-64 flex-shrink-0 border-r border-gray-800 flex flex-col bg-gray-950">
        {/* Connection selector */}
        <div className="border-b border-gray-800 p-3">
          <div className="flex items-center gap-2 mb-2">
            <Database className="h-4 w-4 text-gray-400" />
            <span className="text-xs font-semibold text-gray-400 uppercase tracking-wider">
              Connections
            </span>
          </div>
          {connections.map((conn) => (
            <button
              key={conn.name}
              className={[
                'w-full flex items-center gap-2 px-2 py-2 rounded text-sm text-left mb-1',
                activeConn === conn.name
                  ? 'bg-blue-600 text-white'
                  : 'text-gray-300 hover:bg-gray-800',
              ].join(' ')}
              onClick={() => setActiveConn(conn.name)}
            >
              <span className="truncate font-medium">{conn.label}</span>
              <DriverBadge driver={conn.driver} />
              {conn.read_only && (
                <Lock className="h-3 w-3 text-gray-400 ml-auto flex-shrink-0" />
              )}
            </button>
          ))}
        </div>

        {/* Schema tree */}
        <div className="flex-1 overflow-y-auto">
          <div className="flex items-center gap-2 px-3 py-2 border-b border-gray-800">
            <BookOpen className="h-3.5 w-3.5 text-gray-500" />
            <span className="text-xs font-semibold text-gray-500 uppercase tracking-wider">
              Schema
            </span>
            {!loadingSchema && schema && (
              <button
                className="ml-auto text-gray-600 hover:text-gray-400"
                onClick={() => {
                  if (!activeConn) return;
                  setLoadingSchema(true);
                  getDbSchema(activeConn)
                    .then(setSchema)
                    .catch((e) => setSchemaError(String(e)))
                    .finally(() => setLoadingSchema(false));
                }}
                title="Refresh schema"
              >
                <RefreshCw className="h-3 w-3" />
              </button>
            )}
          </div>

          {loadingSchema && (
            <div className="flex items-center gap-2 px-3 py-3 text-gray-500 text-sm">
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
              Loading…
            </div>
          )}
          {schemaError && (
            <div className="px-3 py-2 text-red-400 text-xs">
              <AlertCircle className="h-3.5 w-3.5 inline mr-1" />
              {schemaError}
            </div>
          )}
          {schema && !loadingSchema && (
            <SchemaTree schema={schema} onClickTable={handleClickTable} />
          )}
        </div>
      </div>

      {/* Right panel — query editor + results */}
      <div className="flex-1 flex flex-col overflow-hidden">
        {/* Query editor */}
        <div className="border-b border-gray-800 p-3 flex-shrink-0">
          <div className="flex items-center gap-2 mb-2">
            <span className="text-xs text-gray-500">
              {activeCfg?.driver === 'mongodb'
                ? 'MongoDB query (JSON): {"collection":"…","filter":{},"limit":20}'
                : 'SQL query (⌘↵ to run)'}
            </span>
            {activeCfg?.read_only && (
              <span className="text-xs text-yellow-600 ml-auto flex items-center gap-1">
                <Lock className="h-3 w-3" /> read-only
              </span>
            )}
          </div>
          <textarea
            className="w-full h-28 bg-gray-900 border border-gray-700 rounded text-sm font-mono text-gray-200 p-2.5 resize-none focus:outline-none focus:border-blue-500"
            placeholder={
              activeCfg?.driver === 'mongodb'
                ? '{"collection": "Papers", "filter": {"categories": "cs.AI"}, "limit": 20}'
                : 'SELECT * FROM table_name LIMIT 50;'
            }
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={handleKeyDown}
            spellCheck={false}
          />
          <div className="flex items-center gap-2 mt-2">
            <button
              className="flex items-center gap-2 px-3 py-1.5 bg-blue-600 hover:bg-blue-500 text-white text-sm rounded font-medium disabled:opacity-50 disabled:cursor-not-allowed"
              onClick={handleRun}
              disabled={running || !query.trim()}
            >
              {running ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <Play className="h-3.5 w-3.5" />
              )}
              Run
            </button>
            {result && (
              <span className="text-xs text-gray-500">
                {result.row_count} row{result.row_count !== 1 ? 's' : ''}
                {result.truncated ? ' (truncated)' : ''}
              </span>
            )}
          </div>
        </div>

        {/* Results */}
        <div className="flex-1 overflow-auto">
          {queryError && (
            <div className="p-4 text-red-400 flex items-start gap-2 text-sm">
              <AlertCircle className="h-4 w-4 flex-shrink-0 mt-0.5" />
              <pre className="whitespace-pre-wrap font-mono text-xs">{queryError}</pre>
            </div>
          )}
          {result && !queryError && <ResultsTable result={result} />}
          {!result && !queryError && !running && (
            <div className="flex items-center justify-center h-full text-gray-600 text-sm">
              Run a query to see results
            </div>
          )}
          {running && (
            <div className="flex items-center justify-center h-full text-gray-400 gap-2 text-sm">
              <Loader2 className="h-4 w-4 animate-spin" />
              Running…
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
