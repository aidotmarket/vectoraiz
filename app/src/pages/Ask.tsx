import { Search, Sparkles, FileText, FolderOpen, MessageSquareText } from "lucide-react";
import { AnswerText } from "../AnswerText";
import { AnswerChoices } from "../components/AnswerChoices";
import { M1_COPY, M2_COPY, readableFolder } from "../lib/desktop";
import type { AppState } from "../hooks/useApp";

export function Ask({ state }: { state: AppState }) {
  const {
    models,
    indexedCount,
    query,
    setQuery,
    pipelineDisabled,
    search,
    answerRunning,
    ask,
    cloud,
    error,
    progress,
    lexicalDegraded,
    hits,
    searchUnavailable,
    cancelAnswer,
    askState,
    choosePath,
    openSetup,
    navigate,
    folder,
    requestIndexFolder,
    answer,
    answerStreaming,
    answeredBy,
    citations,
    transferBusy,
    installing,
    downloadSearch,
    importModels,
    appClients,
    showFirstRunBrand,
    buttonStyle,
    searched,
    modelError,
  } = state;
  const disabled = pipelineDisabled || models?.needs_reindex || !query.trim();
  return (
    <section className="view stack ask" aria-label="Ask your library">
      <header>
        <h2 className="page-heading">Ask your library</h2>
        {models?.last_indexed_folder && (
          <p className="muted library-summary">
            <FolderOpen />
            <span title={readableFolder(models.last_indexed_folder).path}>
              {readableFolder(models.last_indexed_folder).name}
              {indexedCount?.folder === models.last_indexed_folder ? ` · ${indexedCount.count}` : ""}
            </span>
          </p>
        )}
      </header>
      <div className="search-bar">
        <label>
          <span className="sr-only">Question or search</span>
          <Search />
          <input
            id="question"
            placeholder="Ask a question or search your library"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter" && !event.nativeEvent.isComposing && !disabled) void search();
            }}
          />
        </label>
        <button className="button" disabled={disabled} onClick={search}>
          <Search />
          Search
        </button>
        <button className="button primary" disabled={disabled || answerRunning} onClick={ask}>
          <Sparkles />
          Ask
        </button>
      </div>
      {cloud?.default && askState !== "answer" && (
        <span className="chip">
          {cloud.default === "local"
            ? M2_COPY.answered.local
            : M2_COPY.answered[cloud.api_key.provider ?? "anthropic"]}
        </span>
      )}
      {!models && <p>{modelError || "Checking models…"}</p>}
      {models?.ready && !models.last_indexed_folder && !models.needs_reindex && (
        <div className="notice empty-library">
          <FolderOpen />
          Index a folder to search your documents.
          <button className="button" onClick={() => navigate("Library", "#pick-folder")}>
            Open library
          </button>
        </div>
      )}
      {error && <p role="alert">{error}</p>}
      <div role="status" aria-live="polite">
        {progress && <p>{progress}</p>}
        {lexicalDegraded && (
          <p>
            {hits.length > 0
              ? "Keyword search unavailable for some files; showing meaning-based results"
              : "Keyword search unavailable for some files"}
          </p>
        )}
        {searchUnavailable.length > 0 && <p>Unavailable for search: {searchUnavailable.join(", ")}</p>}
      </div>
      {answerRunning && (
        <button className={buttonStyle} onClick={() => void cancelAnswer()}>
          {M2_COPY.cancelAnswer}
        </button>
      )}
      {askState === "cloud_error" && (
        <div className="actions">
          {models?.answer?.state === "ready" && (
            <button className={buttonStyle} onClick={() => void choosePath("local")}>
              {M2_COPY.useLocal}
            </button>
          )}
          <button
            id="cloud-recovery"
            className={buttonStyle}
            onClick={() => void openSetup(cloud?.api_key.provider ?? "anthropic")}
          >
            {M2_COPY.setup}
          </button>
        </div>
      )}
      {models?.needs_reindex && (
        <div className="notice warning stack">
          <p role="alert">Your library needs re-indexing for the new search model.</p>
          <button
            className={buttonStyle}
            disabled={pipelineDisabled}
            onClick={() => {
              navigate("Library", folder.trim() ? "#index-feedback" : "#pick-folder");
              if (folder.trim()) requestIndexFolder();
            }}
          >
            Re-index
          </button>
        </div>
      )}
      {askState === "checking" && models?.answer?.state !== "checking" && <p>{M1_COPY.checking}</p>}
      {(answer || askState === "answer" || answerStreaming) && (
        <article className="card stack answer">
          <h2>
            <MessageSquareText />
            Answer
          </h2>
          {askState === "answer" && <p className="chip success">{M2_COPY.answered[answeredBy]}</p>}
          <div aria-live="polite">
            <AnswerText text={answer} streaming={answerStreaming} />
          </div>
          {citations.length > 0 && (
            <>
              <h2>Sources</h2>
              <ol className="source-cards">
                {citations.map((citation) => (
                  <li className="source-card" key={citation.number}>
                    [{citation.number}] {citation.file_name || `Document ${citation.doc_id.slice(0, 8)}`} ·
                    Page {citation.page}
                  </li>
                ))}
              </ol>
            </>
          )}
        </article>
      )}
      {searched && !hits.length && (
        <div className="empty card">
          <Search />
          <h2>No matches found</h2>
          <p>Try a different word or phrase.</p>
        </div>
      )}
      {hits.length > 0 && (
        <section className="stack matches">
          <h2>
            Matching passages <span className="chip">{hits.length}</span>
          </h2>
          <ol className="stack">
            {hits.map((hit) => (
              <li className="card stack" key={hit.chunk.chunk_id}>
                <h3>
                  <FileText />
                  {hit.file_name || `Document ${hit.chunk.doc_id.slice(0, 8)}`}{" "}
                  <small>Page {hit.chunk.page}</small>
                </h3>
                <p>{hit.chunk.text}</p>
              </li>
            ))}
          </ol>
        </section>
      )}
      {models?.ready &&
        models.last_indexed_folder &&
        !searched &&
        !answer &&
        !progress &&
        !error &&
        !answerStreaming &&
        !models.needs_reindex &&
        !askState && (
          <div className="card empty">
            <Search />
            <h2>Search your documents</h2>
            <p>Search for a phrase or ask a question in your own words.</p>
          </div>
        )}
      {models && !models.ready && (
        <div className="card stack">
          <p>{M1_COPY.searchNeeded}</p>
          <div className="actions">
            <button className="button primary" disabled={transferBusy || installing} onClick={downloadSearch}>
              {M1_COPY.downloadSearch(models.files[0]?.size ?? 0)}
            </button>
            <button className={buttonStyle} disabled={transferBusy || installing} onClick={importModels}>
              Import from a folder
            </button>
          </div>
        </div>
      )}
      {models?.ready &&
        !models.last_indexed_folder &&
        cloud &&
        appClients &&
        !cloud.api_key.enabled &&
        !cloud.api_key.key_present &&
        !cloud.cleanup_pending &&
        !appClients.some((c) => !c.revoked) && (
          <div className="card stack">
            <p>{M1_COPY.firstRun}</p>
            {showFirstRunBrand && <p>{M1_COPY.firstRunBrand}</p>}
          </div>
        )}
      <AnswerChoices state={state} />
    </section>
  );
}
