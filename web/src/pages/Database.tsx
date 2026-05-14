import { useState, useEffect, useCallback, useRef } from 'react';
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
  ChevronLeft,
  ChevronRight as ChevronRightIcon,
  ChevronsLeft,
  ChevronsRight,
  Hash,
} from 'lucide-react';
import type { DbConnection, DbSchema, DbTableInfo, DbQueryResult } from '@/types/api';
import { getDbConnections, getDbSchema, runDbQuery } from '@/lib/api';

// ── Driver badge ──────────────────────────────────────────────────────────────

function DriverBadge({ driver }: { driver: string }) {
  const colors: Record<string, string> = {
    sqlite: 'bg-blue-900 text-blue-200',
    postgres: 'bg-indigo-900 text-indigo-200',
    mysql: 'bg-orange-900 text-orange-200',
    mongodb: 'bg-green-900 text-green-200',
  };
  return (
    <span className={`text-xs px-1.5 py-0.5 rounded font-mono ${colors[driver] ?? 'bg-gray-700 text-gray-300'}`}>
      {driver}
    </span>
  );
}

// ── Schema tree ───────────────────────────────────────────────────────────────

function SchemaTree({ schema, onClickTable }: { schema: DbSchema; onClickTable: (t: DbTableInfo) => void }) {
  const [expanded, setExpanded] = useState<Record<string, boolean>>(() => {
    const init: Record<string, boolean> = {};
    schema.tables.forEach((t) => { init[t.name] = true; });
    return init;
  });

  const toggle = (name: string) => setExpanded((p) => ({ ...p, [name]: !p[name] }));

  if (schema.tables.length === 0) {
    return <p className="text-gray-500 text-xs px-3 py-2">No tables or collections found.</p>;
  }

  return (
    <div className="text-sm select-none">
      {schema.tables.map((table) => (
        <div key={table.name}>
          <button
            className="w-full flex items-center gap-1.5 px-2 py-1 hover:bg-gray-800 text-left group"
            onClick={() => toggle(table.name)}
          >
            {expanded[table.name]
              ? <ChevronDown className="h-3 w-3 text-gray-500 flex-shrink-0" />
              : <ChevronRight className="h-3 w-3 text-gray-500 flex-shrink-0" />}
            <Table className="h-3 w-3 text-blue-400 flex-shrink-0" />
            <span
              className="text-gray-200 font-mono text-xs truncate group-hover:text-blue-300 cursor-pointer"
              onClick={(e) => { e.stopPropagation(); onClickTable(table); }}
            >
              {table.name}
            </span>
            <span className="ml-auto text-gray-600 text-xs opacity-60">{table.kind}</span>
          </button>
          {expanded[table.name] && (
            <div className="ml-6 border-l border-gray-800">
              {table.columns.map((col) => (
                <div key={col.name} className="flex items-baseline gap-2 px-2 py-0.5 text-xs">
                  <span className="text-gray-400 font-mono">{col.name}</span>
                  <span className="text-gray-600 font-mono">{col.data_type}</span>
                </div>
              ))}
            </div>
          )}
        </div>
      ))}
    </div>
  );
}

// ── Results table with pagination ─────────────────────────────────────────────

const PAGE_SIZE = 20;

function ResultsTable({ result }: { result: DbQueryResult }) {
  const [page, setPage] = useState(0);
  const totalPages = Math.max(1, Math.ceil(result.rows.length / PAGE_SIZE));
  const pageRows = result.rows.slice(page * PAGE_SIZE, (page + 1) * PAGE_SIZE);

  // reset to page 0 when result changes
  useEffect(() => { setPage(0); }, [result]);

  if (result.row_count === 0) {
    return <p className="text-gray-500 text-sm p-4">Query returned no rows.</p>;
  }

  return (
    <div className="flex flex-col h-full">
      {/* Toolbar */}
      <div className="flex items-center gap-3 px-3 py-1.5 border-b border-gray-800 bg-gray-950 flex-shrink-0 text-xs text-gray-400">
        <Hash className="h-3.5 w-3.5" />
        <span className="font-medium text-gray-300">{result.row_count} row{result.row_count !== 1 ? 's' : ''}</span>
        {result.truncated && (
          <span className="text-yellow-500">· results truncated by server limit</span>
        )}
        <div className="ml-auto flex items-center gap-1">
          <button onClick={() => setPage(0)} disabled={page === 0} className="p-0.5 hover:text-white disabled:opacity-30">
            <ChevronsLeft className="h-3.5 w-3.5" />
          </button>
          <button onClick={() => setPage((p) => Math.max(0, p - 1))} disabled={page === 0} className="p-0.5 hover:text-white disabled:opacity-30">
            <ChevronLeft className="h-3.5 w-3.5" />
          </button>
          <span className="px-2 tabular-nums">
            {page * PAGE_SIZE + 1}–{Math.min((page + 1) * PAGE_SIZE, result.row_count)} / {result.row_count}
          </span>
          <button onClick={() => setPage((p) => Math.min(totalPages - 1, p + 1))} disabled={page >= totalPages - 1} className="p-0.5 hover:text-white disabled:opacity-30">
            <ChevronRightIcon className="h-3.5 w-3.5" />
          </button>
          <button onClick={() => setPage(totalPages - 1)} disabled={page >= totalPages - 1} className="p-0.5 hover:text-white disabled:opacity-30">
            <ChevronsRight className="h-3.5 w-3.5" />
          </button>
        </div>
      </div>

      {/* Table */}
      <div className="overflow-auto flex-1">
        <table className="w-full text-xs font-mono border-collapse">
          <thead className="sticky top-0 bg-gray-900 z-10">
            <tr>
              <th className="text-left px-2 py-1.5 text-gray-600 border-b border-gray-700 w-8 tabular-nums select-none">#</th>
              {result.columns.map((col) => (
                <th key={col} className="text-left px-3 py-1.5 text-gray-300 border-b border-gray-700 whitespace-nowrap font-semibold">
                  {col}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {pageRows.map((row, ri) => (
              <tr key={ri} className="hover:bg-gray-800/50 even:bg-gray-900/40">
                <td className="px-2 py-1 text-gray-700 border-b border-gray-800/50 tabular-nums text-right select-none">
                  {page * PAGE_SIZE + ri + 1}
                </td>
                {row.map((cell, ci) => {
                  const raw =
                    cell === null ? null
                    : typeof cell === 'object' ? JSON.stringify(cell)
                    : String(cell);
                  const display = raw === null ? 'NULL' : raw;
                  const isLong = display.length > 300;
                  return (
                    <td
                      key={ci}
                      className="px-3 py-1 border-b border-gray-800/50 align-top"
                      style={{ maxWidth: '320px' }}
                    >
                      {raw === null ? (
                        <span className="text-gray-600 italic">NULL</span>
                      ) : (
                        <CellValue value={raw} isLong={isLong} />
                      )}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}

function CellValue({ value, isLong }: { value: string; isLong: boolean }) {
  const [expanded, setExpanded] = useState(false);
  if (!isLong) return <span className="text-gray-300">{value}</span>;
  return (
    <span>
      <span className="text-gray-300">{expanded ? value : value.slice(0, 300) + '…'}</span>
      <button
        className="ml-1 text-blue-500 hover:text-blue-400 text-xs underline"
        onClick={() => setExpanded((e) => !e)}
      >
        {expanded ? 'less' : 'more'}
      </button>
    </span>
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
  const [limit, setLimit] = useState(20);
  const [running, setRunning] = useState(false);
  const [result, setResult] = useState<DbQueryResult | null>(null);
  const [queryError, setQueryError] = useState<string | null>(null);
  const textareaRef = useRef<HTMLTextAreaElement>(null);

  useEffect(() => {
    getDbConnections()
      .then((r) => {
        setConnections(r.connections);
        const first = r.connections[0];
        if (first) setActiveConn(first.name);
      })
      .catch((e) => setConnsError(String(e)))
      .finally(() => setLoadingConns(false));
  }, []);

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
      const r = await runDbQuery(activeConn, query, limit);
      setResult(r);
    } catch (e) {
      setQueryError(String(e));
    } finally {
      setRunning(false);
    }
  }, [activeConn, query, limit]);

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
      setQuery(JSON.stringify({ collection: table.name, filter: {}, limit }, null, 2));
    } else {
      setQuery(`SELECT *\nFROM ${table.name}\nLIMIT ${limit};`);
    }
    setTimeout(() => textareaRef.current?.focus(), 0);
  };

  const refreshSchema = () => {
    if (!activeConn) return;
    setLoadingSchema(true);
    getDbSchema(activeConn)
      .then(setSchema)
      .catch((e) => setSchemaError(String(e)))
      .finally(() => setLoadingSchema(false));
  };

  if (loadingConns) {
    return (
      <div className="flex items-center justify-center h-64 text-gray-400">
        <Loader2 className="h-6 w-6 animate-spin mr-2" /> Loading connections…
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
          No database connections configured. Add a{' '}
          <code className="text-blue-300 bg-gray-800 px-1 rounded">[[db_connections]]</code> section to{' '}
          <code className="text-blue-300 bg-gray-800 px-1 rounded">config.toml</code>:
        </p>
        <pre className="bg-gray-900 border border-gray-700 rounded-lg p-4 text-sm text-gray-300 font-mono overflow-x-auto">
          {`[[db_connections]]\nname = "arxiv"\ndriver = "mongodb"\nuri = "mongodb://host:27017"\ndatabase = "ArXivDB"\nread_only = true\n\n[[db_connections]]\nname = "app"\ndriver = "sqlite"\nuri = "/path/to/app.db"`}
        </pre>
      </div>
    );
  }

  const activeCfg = connections.find((c) => c.name === activeConn);
  const isMongo = activeCfg?.driver === 'mongodb';

  return (
    <div className="flex h-[calc(100vh-4rem)] overflow-hidden">
      {/* Left sidebar */}
      <div className="w-56 flex-shrink-0 border-r border-gray-800 flex flex-col bg-gray-950 overflow-hidden">
        {/* Connections */}
        <div className="border-b border-gray-800 p-2">
          <div className="flex items-center gap-1.5 px-1 mb-1.5">
            <Database className="h-3.5 w-3.5 text-gray-500" />
            <span className="text-xs font-semibold text-gray-500 uppercase tracking-wider">Connections</span>
          </div>
          {connections.map((conn) => (
            <button
              key={conn.name}
              className={[
                'w-full flex items-center gap-1.5 px-2 py-1.5 rounded text-xs text-left mb-0.5',
                activeConn === conn.name ? 'bg-blue-600 text-white' : 'text-gray-300 hover:bg-gray-800',
              ].join(' ')}
              onClick={() => { setActiveConn(conn.name); setResult(null); setQueryError(null); }}
            >
              <span className="truncate font-medium flex-1">{conn.label ?? conn.name}</span>
              <DriverBadge driver={conn.driver} />
              {conn.read_only && <Lock className="h-3 w-3 text-gray-400 flex-shrink-0" />}
            </button>
          ))}
        </div>

        {/* Schema tree */}
        <div className="flex items-center gap-1.5 px-2 py-1.5 border-b border-gray-800 flex-shrink-0">
          <BookOpen className="h-3 w-3 text-gray-500" />
          <span className="text-xs font-semibold text-gray-500 uppercase tracking-wider">Schema</span>
          <button
            className="ml-auto text-gray-600 hover:text-gray-400 disabled:opacity-30"
            onClick={refreshSchema}
            disabled={loadingSchema}
            title="Refresh"
          >
            <RefreshCw className={`h-3 w-3 ${loadingSchema ? 'animate-spin' : ''}`} />
          </button>
        </div>
        <div className="flex-1 overflow-y-auto">
          {loadingSchema && (
            <div className="flex items-center gap-2 px-3 py-3 text-gray-500 text-xs">
              <Loader2 className="h-3 w-3 animate-spin" /> Loading…
            </div>
          )}
          {schemaError && (
            <div className="px-3 py-2 text-red-400 text-xs">
              <AlertCircle className="h-3 w-3 inline mr-1" />{schemaError}
            </div>
          )}
          {schema && !loadingSchema && (
            <SchemaTree schema={schema} onClickTable={handleClickTable} />
          )}
        </div>
      </div>

      {/* Main area */}
      <div className="flex-1 flex flex-col overflow-hidden">
        {/* Query toolbar */}
        <div className="border-b border-gray-800 flex-shrink-0">
          <div className="flex items-center gap-2 px-3 py-1.5 border-b border-gray-800/50 bg-gray-950/50">
            <span className="text-xs text-gray-500 font-mono">
              {isMongo
                ? 'MongoDB query (JSON): {"collection":"…","filter":{},"limit":20}'
                : 'SQL · ⌘↵ to run'}
            </span>
            {activeCfg?.read_only && (
              <span className="ml-auto text-xs text-yellow-600 flex items-center gap-1">
                <Lock className="h-3 w-3" /> read-only
              </span>
            )}
          </div>
          <textarea
            ref={textareaRef}
            className="w-full h-32 bg-transparent border-0 text-sm font-mono text-gray-200 p-3 resize-none focus:outline-none"
            placeholder={
              isMongo
                ? '{"collection": "Papers", "filter": {"categories": "cs.LG"}, "limit": 20}'
                : 'SELECT * FROM table_name LIMIT 50;'
            }
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={handleKeyDown}
            spellCheck={false}
          />
          <div className="flex items-center gap-2 px-3 py-2 border-t border-gray-800/50">
            <button
              className="flex items-center gap-1.5 px-3 py-1.5 bg-blue-600 hover:bg-blue-500 text-white text-sm rounded font-medium disabled:opacity-50"
              onClick={handleRun}
              disabled={running || !query.trim()}
            >
              {running ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Play className="h-3.5 w-3.5" />}
              Run
            </button>
            <div className="flex items-center gap-1 text-xs text-gray-500">
              <span>Limit</span>
              <input
                type="number"
                min={1}
                max={5000}
                value={limit}
                onChange={(e) => setLimit(Math.max(1, parseInt(e.target.value) || 20))}
                className="w-16 bg-gray-800 border border-gray-700 rounded px-1.5 py-0.5 text-gray-300 text-xs font-mono focus:outline-none focus:border-blue-500"
              />
              <span>rows</span>
            </div>
            {result && (
              <span className="ml-auto text-xs text-gray-500">
                {result.row_count} row{result.row_count !== 1 ? 's' : ''}{result.truncated ? ' (limited)' : ''}
              </span>
            )}
          </div>
        </div>

        {/* Results */}
        <div className="flex-1 overflow-hidden flex flex-col">
          {queryError && (
            <div className="p-4 text-red-400 flex items-start gap-2 text-sm flex-shrink-0">
              <AlertCircle className="h-4 w-4 flex-shrink-0 mt-0.5" />
              <pre className="whitespace-pre-wrap font-mono text-xs">{queryError}</pre>
            </div>
          )}
          {result && !queryError && <ResultsTable result={result} />}
          {!result && !queryError && !running && (
            <div className="flex items-center justify-center flex-1 text-gray-700 text-sm">
              Click a table or write a query and press Run
            </div>
          )}
          {running && (
            <div className="flex items-center justify-center flex-1 text-gray-400 gap-2 text-sm">
              <Loader2 className="h-4 w-4 animate-spin" /> Running…
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
