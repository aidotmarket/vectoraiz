import { StrictMode } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import App, { readableFolder, formatIndexProgress } from "./App";
import { version } from "../package.json";
import { licenceName } from "./licence";
import { readFileSync } from "node:fs";

const listingCurrent = {pack_id: "550e8400-e29b-41d4-a716-446655440000", generation: "550e8400-e29b-41d4-a716-446655440001", review_hash: "a".repeat(64)};
function listingFixture() {
  const inventory = Array.from({length: 53}, (_, index) => ({location: `manifest.json/property/${index}`, kind: "property", value: `complete value ${index}`, warning: false}));
  inventory[0] = {location: "README.md", kind: "text", value: "Confidential Project Orion", warning: true};
  inventory[1] = {location: `documents.parquet/id/${"b".repeat(64)}/column/2`, kind: "title", value: "Document B", warning: false};
  inventory[2] = {location: `chunks.parquet/id/${"c".repeat(64)}/column/4`, kind: "heading_path", value: '["Heading B"]', warning: false};
  for (const [index, value] of ["embedding", "doc_id", "chunk_id", "text", "title", "language", "server_protected"].entries()) {
    inventory[index + 3] = {location: `${index % 2 ? "documents" : "chunks"}.parquet/column/${index}/name`, kind: "column", value, warning: false};
  }
  return {metadata_inventory: [...inventory, {location: "manifest.json/date_ranges", kind: "value", value: null, warning: false}], warnings: ["README.md: text"], exclusions: [], accepted_review_hash: null as string | null};
}
function mockListing(protectedColumns = ["embedding", "doc_id", "chunk_id", "text"]) {
  let review = listingFixture();
  invoke.mockImplementation(async (command: string, args: unknown) => {
    const params = args as {changes?: {edits: Record<string, string>}};
    if (command === "listing_status") return {listing_authority_preview_v1: true, code: "REVIEW_REQUIRED", reason: "Review required"};
    if (command === "listing_sources") return {pack_id: listingCurrent.pack_id, protected_columns: protectedColumns, sources: [
      {source: "private.md", artifact: "originals-0001.zip!document-0001.md", format: "md", supported: true},
      {source: "unsupported.pdf", artifact: "originals-0001.zip!document-0002.pdf", format: "pdf", supported: false},
    ]};
    if (command === "listing_rebuild") {
      review = listingFixture();
      if (params.changes?.edits["README.md"]) review.metadata_inventory[0].value = params.changes.edits["README.md"];
      return {current: listingCurrent, review};
    }
    if (command === "listing_review") return {...review, accepted_review_hash: listingCurrent.review_hash,
      staged_artifacts: [{artifact: "review/documents.parquet"}]};
    return {available: false};
  });
}
async function openListing() {
  render(<App />);
  await userEvent.click(await screen.findByRole("link", {name: "Published Data"}));
  await userEvent.click(await screen.findByRole("button", {name: "Review what your buyer receives"}));
  return screen.findByRole("region", {name: "What your buyer receives"});
}

it("keeps Published Data available without preview and reflects the current index and staged draft", async () => {
  modelsInvoke.mockResolvedValue({...readyModels, last_indexed_folder: "/reports"});
  render(<App />);
  const link = screen.getByRole("link", {name: "Published Data"});
  fireEvent.click(link);
  expect(await screen.findByText("Indexed — ready when publishing is enabled")).toBeVisible();
  expect(screen.getByText(/Live listing submission opens when enabled/)).toBeVisible();
  expect(screen.queryByRole("button", {name: /submit|publish/i})).not.toBeInTheDocument();
  expect(invoke).not.toHaveBeenCalledWith("listing_sources", undefined);
  mockListing();
  fireEvent.click(screen.getByRole("link", {name: "Manage Data"}));
  expect(screen.getByRole("tab", {name: "Fixed"})).toHaveAttribute("aria-selected", "true");
  fireEvent.click(link);
  fireEvent.click(await screen.findByRole("button", {name: "Review what your buyer receives"}));
  fireEvent.click(await screen.findByRole("checkbox", {name: /Include unsupported.pdf/}));
  fireEvent.click(screen.getByRole("button", {name: "Rebuild purchaser preview"}));
  const accept = await screen.findByRole("button", {name: "Accept this exact generation"});
  expect(screen.getByText("Indexed — ready to prepare")).toBeVisible();
  expect(screen.queryByText("Draft staged")).toBeNull();
  fireEvent.click(screen.getByRole("checkbox", {name: /I reviewed/}));
  fireEvent.click(accept);
  expect(await screen.findByText("Draft staged")).toBeVisible();
  expect(at("Published").getByText("Draft staged")).toBeVisible();
  expect(screen.getByRole("table", {name: "Indexed folder"})).toBeVisible();
  expect(screen.queryByText("Published", {selector: ".chip"})).toBeNull();
});

it("offers the browser prompt independently of local control and keeps advanced setup collapsed", async () => {
  const user = userEvent.setup();
  const guideDir = "../crates/vz-pack/src/pii_scrub";
  const guideTemplate = readFileSync(guideDir + "/handoff.rs", "utf8");
  const guideSchema = readFileSync(guideDir + "/handoff-schema.json", "utf8");
  const template = guideTemplate.split('r#"')[1].split('"#,')[0];
  const guide_markdown = template
    .replaceAll("{{", "{").replaceAll("}}", "}").replace("{schema}", guideSchema);
  piiInvoke.mockResolvedValue({ guide_markdown });
  render(<App />);
  await user.click(screen.getByRole("link", {name: "Connect to My AI"}));
  expect(screen.getByText(/Advanced: Claude Desktop/).closest("details")!.open).toBe(false);
  await user.click(screen.getByText("Browser AI and saved configuration"));
  await user.click(screen.getByRole("button", {name: "Copy self-contained browser prompt"}));
  await screen.findByText("Prompt copied.");
  const prompt = await navigator.clipboard.readText();
  expect(prompt).toContain("## Session paths");
  expect(prompt).toContain("## Ask me four questions");
  expect(prompt).toContain(guideSchema.trim());
  expect(prompt).not.toMatch(/live API|Live local control|control\.sock|\/v1\/|authorize|bearer|token in memory/i);
  expect(piiInvoke).toHaveBeenCalledWith("pii_prepare_ai_handoff", undefined);
  expect(piiInvoke).not.toHaveBeenCalledWith("ai_control_start", expect.anything());
});

it("prepares a Gateway handoff only after acceptance and clears it when the draft changes", async () => {
  mockListing();
  const original = invoke.getMockImplementation()!;
  invoke.mockImplementation((command, args) => command === "get_listing_handoff" ? {handoff: "local-draft"} : original(command, args));
  const review = within(await openListing());
  fireEvent.click(await review.findByRole("checkbox", {name: /Include unsupported.pdf/}));
  fireEvent.click(review.getByRole("button", {name: "Rebuild purchaser preview"}));
  const accept = await review.findByRole("button", {name: "Accept this exact generation"});
  expect(review.queryByRole("region", {name: "ai.market draft"})).toBeNull();
  fireEvent.click(review.getByRole("checkbox", {name: /I reviewed/}));
  fireEvent.click(accept);
  const draft = within(await review.findByRole("region", {name: "ai.market draft"}));
  fireEvent.change(draft.getByLabelText("Title"), {target: {value: "Reports"}});
  fireEvent.click(draft.getByRole("checkbox", {name: /rights/}));
  fireEvent.click(draft.getByRole("button", {name: "Prepare listing handoff"}));
  expect(await draft.findByDisplayValue("local-draft")).toBeVisible();
  expect(invoke).toHaveBeenCalledWith("get_listing_handoff", {
    current: listingCurrent,
    request: {
      draft: {title: "Reports", brief: "", description: "", category: "", tags: ""},
      target: {type: "gateway", names: ["documents.parquet"]},
    },
  });
  fireEvent.change(draft.getByLabelText("Title"), {target: {value: "Updated"}});
  expect(draft.queryByDisplayValue("local-draft")).toBeNull();
});

it("requires explicit unsupported exclusions, exposes full inventory pages/search and never preselects acceptance", async () => {
  mockListing();
  const region = within(await openListing());
  await waitFor(() => expect(region.getByRole("button", {name: "Rebuild purchaser preview"})).toBeDisabled());
  await userEvent.click(region.getByRole("checkbox", {name: /Include unsupported.pdf/}));
  await userEvent.click(region.getByRole("button", {name: "Rebuild purchaser preview"}));
  const accept = await region.findByRole("button", {name: "Accept this exact generation"});
  expect(accept).toBeDisabled();
  const confirm = region.getByRole("checkbox", {name: /I reviewed the complete purchaser inventory/});
  expect(confirm).not.toBeChecked();
  expect(region.getByText("Confidential Project Orion")).toBeInTheDocument();
  expect(region.queryByText("complete value 52")).not.toBeInTheDocument();
  await userEvent.click(region.getByRole("button", {name: "Next inventory page"}));
  expect(region.getByText("complete value 52")).toBeInTheDocument();
  expect(region.getByText("Unknown / absent")).toBeInTheDocument();
  await userEvent.type(region.getByRole("searchbox", {name: "Search delivered inventory"}), "README");
  expect(region.getByText("Confidential Project Orion")).toBeInTheDocument();
  await userEvent.click(confirm); await userEvent.click(accept);
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("listing_review", {current: listingCurrent, accept: true}));
  expect(await region.findByText(`Accepted review: ${listingCurrent.review_hash}`)).toBeInTheDocument();
});

it("maps private source names to the projection keys used by inventory and warnings", async () => {
  mockListing();
  const original = invoke.getMockImplementation()!;
  const key = `projection/${"d".repeat(64)}`;
  invoke.mockImplementation(async (command, args) => {
    const result = await original(command, args);
    if (command !== "listing_rebuild") return result;
    const built = result as {current: typeof listingCurrent; review: ReturnType<typeof listingFixture>};
    return {...built, source_mapping: {"private.md": key}, review: {...built.review,
      projection_inventory: [{location: `${key}/text/1`, kind: "projection text: included", value: "Mapped content", warning: true}],
      warnings: [`${key}: mandatory drop deletions: 0`]}};
  });
  const region = within(await openListing());
  await userEvent.click(await region.findByRole("checkbox", {name: /Include unsupported.pdf/}));
  await userEvent.click(region.getByRole("button", {name: "Rebuild purchaser preview"}));
  await region.findByRole("button", {name: "Accept this exact generation"});
  expect(region.getByRole("checkbox", {name: `Include private.md → ${key} (supported)`})).toBeChecked();
  expect(region.getByText(`Warning: ${key}: mandatory drop deletions: 0`)).toBeInTheDocument();
  await userEvent.click(region.getByRole("checkbox", {name: /Show private projection nodes/}));
  expect(region.getByText(`${key}/text/1`)).toBeInTheDocument();
});

it("omits hidden content by default and requires a fresh review after inclusion", async () => {
  mockListing();
  const original = invoke.getMockImplementation()!;
  invoke.mockImplementation(async (command, args) => {
    const result = await original(command, args);
    if (command !== "listing_rebuild") return result;
    const built = result as {current: typeof listingCurrent; review: ReturnType<typeof listingFixture> & {projection_inventory?: {location: string; kind: string; value: string; warning: boolean}[]}};
    built.review.projection_inventory = [{location: "projection/document/word/document.xml/t[1]", kind: "projection text (hidden): omitted", value: "Private hidden text", warning: true}];
    return built;
  });
  const region = within(await openListing());
  const hidden = region.getByRole("checkbox", {name: /Include supported hidden content/});
  expect(hidden).not.toBeChecked();
  expect(region.getByText("The seller attests: chunks, embeddings and metadata; no source files are delivered.")).toBeInTheDocument();
  await userEvent.click(await region.findByRole("checkbox", {name: /Include unsupported.pdf/}));
  await userEvent.click(region.getByRole("button", {name: "Rebuild purchaser preview"}));
  await region.findByRole("button", {name: "Accept this exact generation"});
  expect(region.queryByText("Private hidden text")).not.toBeInTheDocument();
  await userEvent.click(region.getByRole("checkbox", {name: /Show private projection nodes/}));
  expect(region.getByText("Private hidden text")).toBeInTheDocument();
  expect(region.queryByRole("button", {name: /Edit projection/})).not.toBeInTheDocument();
  await userEvent.click(hidden);
  expect(region.getByRole("button", {name: "Accept this exact generation"})).toBeDisabled();
  await userEvent.click(region.getByRole("button", {name: "Rebuild purchaser preview"}));
  await waitFor(() => expect(invoke).toHaveBeenLastCalledWith("listing_rebuild", {packId: listingCurrent.pack_id, changes: {edits: {}, exclusions: ["unsupported.pdf"], identity_terms: [], origin: listingCurrent, include_hidden: true}}));
});

it("shows PDF and HTML extraction counts, hidden locations and named PDF refusals", async () => {
  mockListing();
  const original = invoke.getMockImplementation()!;
  invoke.mockImplementation(async (command, args) => command === "listing_sources" ? {
    pack_id: listingCurrent.pack_id, protected_columns: [], sources: [
      {source: "text.pdf", artifact: "projection/document-0001", format: "pdf", supported: true, projection_summary: {mandatory_drops: {properties: 2, annotations: 1, "hidden-form-data": 0, "no-text-pages": 1}, hidden_locations: [], included_pdf_segments: {invisible: 1, off_page: 1}, warning: "Invisible text: 1 included segments; off-page text: 1 included segments. These remain included content."}},
      {source: "page.html", artifact: "projection/document-0002", format: "html", supported: true, projection_summary: {mandatory_drops: {comments: 1, "active-markup": 2, "hidden-form-data": 1}, hidden_locations: ["html/node[7]"]}},
      {source: "layers.pdf", artifact: "projection/document-0003", format: "pdf", supported: false, refusal: "PROJECTION_PDF_OPTIONAL_CONTENT_STATE_UNPROVEN"},
    ],
  } : original(command, args));
  const region = within(await openListing());
  expect(region.getAllByText("Source format: PDF")).toHaveLength(2);
  expect(region.getByText("Source format: HTML")).toBeInTheDocument();
  expect(region.getByRole("checkbox", {name: /layers.pdf.*PROJECTION_PDF_OPTIONAL_CONTENT_STATE_UNPROVEN/})).toBeChecked();
  expect(region.getByText(/properties: 2; annotations: 1; hidden-form-data: 0; no-text-pages: 1/)).toBeInTheDocument();
  expect(region.getByText(/Included PDF segments: invisible 1; off-page 1/)).toBeInTheDocument();
  expect(region.getByText("html/node[7]: hidden, omitted by default")).toBeInTheDocument();
  expect(region.getByRole("checkbox", {name: /Include supported hidden content/})).not.toBeChecked();
  expect(region.getByRole("button", {name: "Rebuild purchaser preview"})).toBeDisabled();
});

it("applies real edits through rebuild, invalidates acceptance, restores focus and surfaces stale-generation errors", async () => {
  mockListing();
  const region = within(await openListing());
  await userEvent.click(await region.findByRole("checkbox", {name: /Include unsupported.pdf/}));
  await userEvent.click(region.getByRole("button", {name: "Rebuild purchaser preview"}));
  const edit = await region.findByRole("button", {name: "Edit README.md"});
  edit.focus(); await userEvent.keyboard("{Enter}");
  const replacement = region.getByRole("textbox", {name: "Replacement value"});
  expect(replacement).toHaveFocus();
  await userEvent.clear(replacement); await userEvent.type(replacement, "Reviewed delivered text");
  await userEvent.click(region.getByRole("button", {name: "Apply change and require rebuild"}));
  expect(edit).toHaveFocus();
  expect(region.getByRole("button", {name: "Accept this exact generation"})).toBeDisabled();
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("listing_invalidate", {current: listingCurrent}));
  await userEvent.click(region.getByRole("button", {name: "Rebuild purchaser preview"}));
  expect(await region.findByText("Reviewed delivered text")).toBeInTheDocument();
  expect(invoke).toHaveBeenCalledWith("listing_rebuild", {packId: listingCurrent.pack_id, changes: {edits: {"README.md": "Reviewed delivered text"}, exclusions: ["unsupported.pdf"], identity_terms: [], origin: listingCurrent, include_hidden: false}});
  const original = invoke.getMockImplementation()!;
  invoke.mockImplementation((command, args) => command === "listing_review" ? Promise.reject({code: "STALE_GENERATION", reason: "Source changed. Rebuild required."}) : original(command, args));
  await userEvent.click(region.getByRole("checkbox", {name: /I reviewed the complete purchaser inventory/}));
  await userEvent.click(region.getByRole("button", {name: "Accept this exact generation"}));
  expect(await region.findByRole("alert")).toHaveTextContent("Source changed. Rebuild required.");
  expect(region.getByRole("button", {name: "Accept this exact generation"})).toBeDisabled();
});

it("sends document and chunk edits with their stable inventory identities", async () => {
  mockListing();
  const region = within(await openListing());
  await userEvent.click(await region.findByRole("checkbox", {name: /Include unsupported.pdf/}));
  await userEvent.click(region.getByRole("button", {name: "Rebuild purchaser preview"}));
  const title = `documents.parquet/id/${"b".repeat(64)}/column/2`;
  const heading = `chunks.parquet/id/${"c".repeat(64)}/column/4`;
  const edits = {[title]: "Reviewed B", [heading]: '["Reviewed B heading"]'};
  for (const [location, value] of Object.entries(edits)) {
    await userEvent.click(await region.findByRole("button", {name: `Edit ${location}`}));
    const replacement = region.getByRole("textbox", {name: "Replacement value"});
    fireEvent.change(replacement, {target: {value}});
    await userEvent.click(region.getByRole("button", {name: "Apply change and require rebuild"}));
  }
  await userEvent.click(region.getByRole("button", {name: "Rebuild purchaser preview"}));
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("listing_rebuild", {packId: listingCurrent.pack_id, changes: {edits, exclusions: ["unsupported.pdf"], identity_terms: [], origin: listingCurrent, include_hidden: false}}));
});

it("binds Office body, cell and notes edits to their originating generation", async () => {
  mockListing();
  const original = invoke.getMockImplementation()!;
  const locations = ["docx!word/document.xml/body/text", "xlsx!xl/worksheets/sheet1.xml/cell/B7/text", "pptx!ppt/notesSlides/notes1.xml/shape/2/text"]
    .map((node, index) => `originals-0001.zip!document-000${index + 1}.${node}`);
  invoke.mockImplementation(async (command, args) => {
    const result = await original(command, args);
    if (command !== "listing_rebuild") return result;
    const built = result as {current: typeof listingCurrent; review: ReturnType<typeof listingFixture>};
    built.review.metadata_inventory.unshift(...locations.map(location => ({location, kind: "Office text", value: "Office content", warning: true})));
    return built;
  });
  const region = within(await openListing());
  await userEvent.click(await region.findByRole("checkbox", {name: /Include unsupported.pdf/}));
  await userEvent.click(region.getByRole("button", {name: "Rebuild purchaser preview"}));
  const edits: Record<string, string> = {};
  for (const location of locations) {
    await userEvent.click(await region.findByRole("button", {name: `Edit ${location}`}));
    edits[location] = "Reviewed Office replacement";
    fireEvent.change(region.getByRole("textbox", {name: "Replacement value"}), {target: {value: edits[location]}});
    await userEvent.click(region.getByRole("button", {name: "Apply change and require rebuild"}));
  }
  await userEvent.click(region.getByRole("button", {name: "Rebuild purchaser preview"}));
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("listing_rebuild", {packId: listingCurrent.pack_id, changes: {edits, exclusions: ["unsupported.pdf"], identity_terms: [], origin: listingCurrent, include_hidden: false}}));
  expect(invoke).toHaveBeenCalledWith("listing_invalidate", {current: listingCurrent});
});

it("uses the backend protected set to hide structural column edits and keeps descriptive columns editable", async () => {
  mockListing(["embedding", "doc_id", "chunk_id", "text", "server_protected"]);
  const region = within(await openListing());
  await userEvent.click(await region.findByRole("checkbox", {name: /Include unsupported.pdf/}));
  await userEvent.click(region.getByRole("button", {name: "Rebuild purchaser preview"}));
  await region.findByRole("button", {name: "Accept this exact generation"});
  for (const entry of listingFixture().metadata_inventory.filter(entry => entry.location.endsWith("/name"))) {
    expect(region.getByText(entry.value!)).toBeInTheDocument();
    const edit = region.queryByRole("button", {name: `Edit ${entry.location}`});
    if (["title", "language"].includes(entry.value!)) expect(edit).toBeEnabled();
    else expect(edit).not.toBeInTheDocument();
  }
});

it("hides purchaser review when the exposure flag is off or managed policy denies", async () => {
  invoke.mockImplementation(async command => command === "listing_status" ? {listing_authority_preview_v1: true, code: "POLICY_DENIED", reason: "Contact IT"} : {available: false});
  render(<App />); at("About");
  await screen.findByText("Contact IT");
  expect(screen.queryByRole("button", {name: "Review what your buyer receives"})).not.toBeInTheDocument();
  expect(invoke.mock.calls.some(([command]) => command === "listing_sources")).toBe(false);
});

const { invoke, modelsInvoke, cloudInvoke, appInvoke, modelEvents, appEvents } = vi.hoisted(() => ({ invoke: vi.fn(), appInvoke: vi.fn(), modelsInvoke: vi.fn(), cloudInvoke: vi.fn(), appEvents: { callback: undefined as undefined | (() => void) }, modelEvents: { callback: undefined as undefined | (() => void) } }));
const { piiInvoke, cleanedListInvoke, scrubEvents, dragEvents, controlEvent } = vi.hoisted(() => ({
  cleanedListInvoke: vi.fn(),
  dragEvents: new Set<(event: { payload: { type: string; paths: string[] } }) => void>(),
  piiInvoke: vi.fn(),
  scrubEvents: new Map<string, (event: { payload: unknown }) => void>(),
  controlEvent: { callback: undefined as undefined | ((event: { payload: unknown }) => void) },
}));
vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: async (callback: (event: { payload: { type: string; paths: string[] } }) => void) => {
      dragEvents.add(callback);
      return () => dragEvents.delete(callback);
    },
  }),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (event: string, callback: () => void) => {
    if (event === "ai-control-state") {
      controlEvent.callback = callback;
      return () => { if (controlEvent.callback === callback) controlEvent.callback = undefined; };
    }
    if (event.startsWith("pii-")) {
      scrubEvents.set(event, callback);
      return () => scrubEvents.delete(event);
    }
    const target = event === "mcp-activity" ? appEvents : modelEvents;
    target.callback = callback;
    return () => { if (target.callback === callback) target.callback = undefined; };
  },
}));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (command: string, args: unknown) => command === "cleaned_outputs_list" ? cleanedListInvoke() : command.startsWith("pii_") || command.startsWith("ai_control_") ? piiInvoke(command, args) : command.startsWith("app_") ? appInvoke(command, args) : command === "cloud_status" || command.startsWith("api_key_") || command === "answer_path_set" ? cloudInvoke(command, args) : command.startsWith("models_") ? modelsInvoke(command, args) : invoke(command, args),
  Channel: class { onmessage = (_: unknown) => {}; },
}));
const readyModels = { ready: true, files: [] };
const missingModels = { ready: false, files: [{ name: "Embedding model", file: "test.gguf", size: 100, license: "MIT", source: "https://example.com/model", verified: false }] };
afterEach(() => { cleanup(); vi.unstubAllGlobals(); vi.resetAllMocks(); });
beforeEach(() => {
  localStorage.clear();
  cleanedListInvoke.mockResolvedValue([]);
  piiInvoke.mockRejectedValue("Command not found");
  appInvoke.mockResolvedValue({enabled:false,off:false,clients:[],recent:[]});
  cloudInvoke.mockResolvedValue({default:"local",api_key:{enabled:false,provider:null,key_present:false,key_last4:null},consent_current:false,cleanup_pending:false});
  invoke.mockResolvedValue({ available: false });
  modelsInvoke.mockResolvedValue(readyModels);
});
// Select the owning view and panel before interacting with its controls.
function at(view: "Search" | "Raw" | "Fixed" | "Published" | "Connect to My AI" | "Settings" | "Diagnostics" | "Models" | "About" | "Updates") {
  const panel = {
    Raw: "Raw", Fixed: "Fixed", Published: "Published",
    Settings: "Prerequisites & Connections", Models: "Install Models",
    Updates: "General & About", About: "General & About", Diagnostics: "General & About",
    Search: undefined, "Connect to My AI": undefined,
  }[view];
  const name = ["Raw", "Fixed", "Published"].includes(view) ? "Manage Data" : panel ? "Settings" : view;
  const link = within(screen.getByRole("navigation", {name: "Main navigation"})).getByRole("link", {name});
  if (!link.hasAttribute("aria-current")) fireEvent.click(link);
  if (panel) {
    const tab = screen.getByRole("tab", {name: panel});
    if (tab.getAttribute("aria-selected") !== "true") fireEvent.click(tab);
  }
  if (view === "Connect to My AI") {
    const advanced = screen.getByText("Advanced: Claude Desktop & local MCP extensions").closest("details")!;
    if (!advanced.open) fireEvent.click(advanced.querySelector("summary")!);
  }
  if (view === "Diagnostics") {
    const details = screen.getByText("Network activity and diagnostics").closest("details")!;
    if (!details.open) fireEvent.click(screen.getByText("Network activity and diagnostics"));
    // jsdom does not implement the details toggle default action consistently.
    if (!details.open) details.open = true;
  }
  return screen;
}
async function pathField() {
  at("Raw");
  const summary = await screen.findByText("Enter a path instead");
  if (!summary.closest("details")!.open) fireEvent.click(summary);
  return screen.getByLabelText("Folder");
}
function controlView(name: string) {
  return at(name === "Index folder" ? "Raw" : name === "Run self-test" ? "Diagnostics" : "Search");
}
async function typeQuery() {
  await userEvent.type(at("Search").getByLabelText("Question or search"), "Retention policy?");
}
const installCalls = () => vi.mocked(invoke).mock.calls.filter(([command]) => command === "update_install");
const selfTestCalls = () => vi.mocked(invoke).mock.calls.filter(([command]) => command === "self_test");
const updateButton = () => at("Updates").getByRole("button", { name: "Check for updates" });
const installButton = () => screen.getByRole("button", { name: "Install and restart" });
const available = { available: true, version: "0.0.3" };
async function renderAvailable() {
  render(<App />);
  await screen.findByText("vectorAIz 0.0.3 is available");
  await waitFor(() => expect(updateButton()).toBeEnabled());
}
function deferred() {
  let resolve!: (value: unknown) => void;
  let reject!: (cause: unknown) => void;
  const promise = new Promise((done, fail) => { resolve = done; reject = fail; });
  return { promise, resolve, reject };
}

it("invokes the self-test only on click and displays its platform result", async () => {
  vi.mocked(invoke).mockResolvedValue({ status: "OK", version, os: "macos", arch: "aarch64" });
  render(<App />);
  expect(screen.getByText(new RegExp(`Version ${version.replaceAll('.', '\\.')}`))).toBeInTheDocument();
  expect(selfTestCalls()).toHaveLength(0);
  await userEvent.click(at("Diagnostics").getByRole("button", { name: "Run self-test" }));
  await waitFor(() => expect(screen.getByRole("status")).toHaveTextContent('"status": "OK"'));
  expect(screen.getByRole("status")).toHaveTextContent("aarch64");
  expect(selfTestCalls()).toEqual([["self_test", undefined]]);
});

it("reports an IPC failure and lets the user retry", async () => {
  vi.mocked(invoke).mockRejectedValue("Self-test unavailable");
  render(<App />);
  await userEvent.click(at("Diagnostics").getByRole("button", { name: "Run self-test" }));
  expect(await screen.findByText("Self-test unavailable")).toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(at("Diagnostics").getByRole("button", { name: "Run self-test" })).toBeEnabled();
});

it("disables the button while the command is pending", async () => {
  let complete!: (value: unknown) => void;
  vi.mocked(invoke).mockImplementation(() => new Promise(resolve => { complete = resolve; }));
  render(<App />);
  await userEvent.click(at("Diagnostics").getByRole("button", { name: "Run self-test" }));
  expect(at("Diagnostics").getByRole("button", { name: "Running…" })).toBeDisabled();
  complete({ status: "OK", version, os: "macos", arch: "aarch64" });
  await waitFor(() => expect(at("Diagnostics").getByRole("button", { name: "Run self-test" })).toBeEnabled());
});

it("disables Search and Ask until the user enters a query", async () => {
  render(<App />);
  const input = at("Search").getByPlaceholderText("Ask a question or search your library");
  const search = screen.getByRole("button", { name: "Search" });
  const ask = screen.getByRole("button", { name: "Ask" });
  await screen.findByText(/Your library is ready to search/);
  expect(input).toHaveValue("");
  expect(search).toBeDisabled();
  expect(ask).toBeDisabled();
  await userEvent.type(input, "   ");
  expect(search).toBeDisabled();
  expect(ask).toBeDisabled();
  await typeQuery();
  expect(search).toBeEnabled();
  expect(ask).toBeEnabled();
});

it("indexes with progress then runs a search and a streaming chat", async () => {
  vi.mocked(invoke).mockImplementation(async (command, args) => {
    const params = args as Record<string, unknown>;
    if (command === "pipeline_index") {
      (params.progress as { onmessage: (p: unknown) => void }).onmessage({ completed: 1, failed: 0, skipped: 0, total: 1, path: "fixture.txt" });
      return {};
    }
    if (command === "pipeline_search") return { hits: [{ chunk: { chunk_id: "c", doc_id: "doc", page: 1, text: "thirty days" }, score: 1 }], unavailable: [] };
    if (command === "pipeline_ask") {
      (params.tokens as { onmessage: (p: unknown) => void }).onmessage("Thirty days [1].");
      return { kind: "answer", text: "Thirty days [1].", citations: [{ number: 1, doc_id: "doc", page: 1 }] };
    }
    throw new Error("Unexpected command");
  });
  render(<App />);
  await typeQuery();
  await userEvent.type(await pathField(), "/documents");
  await userEvent.click(at("Raw").getByRole("button", { name: "Index folder" }));
  expect(screen.getByRole("status")).toHaveTextContent("1/1 · 1 indexed · 0 skipped · 0 failed · fixture.txt");
  await userEvent.click(at("Search").getByRole("button", { name: "Search" }));
  expect(await screen.findByText("thirty days")).toBeInTheDocument();
  await userEvent.click(at("Search").getByRole("button", { name: "Ask" }));
  expect(await screen.findByText("Thirty days [1].")).toBeInTheDocument();
  expect(screen.getByText(/\[1\] Document doc/)).toBeInTheDocument();
});


it("checks once under StrictMode, shows nothing for no update, and never installs", async () => {
  render(<StrictMode><App /></StrictMode>);
  await waitFor(() => expect(updateButton()).toBeEnabled());
  expect(invoke.mock.calls.filter(([command]) => command === "update_check")).toEqual([["update_check", { startup: true }]]);
  expect(screen.queryByText(/is available/)).not.toBeInTheDocument();
  expect(screen.queryByText(/up to date/)).not.toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(installCalls()).toHaveLength(0);
});

it("keeps a failed startup check silent", async () => {
  vi.mocked(invoke).mockRejectedValue("offline");
  render(<App />);
  await waitFor(() => expect(updateButton()).toBeEnabled());
  expect(screen.queryByText(/Couldn't|offline|up to date|is available/)).not.toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(installCalls()).toHaveLength(0);
});

it("reports up to date only for a manual check without installing", async () => {
  render(<App />);
  await waitFor(() => expect(updateButton()).toBeEnabled());
  await userEvent.click(updateButton());
  expect(await screen.findByText("vectorAIz is up to date.")).toBeInTheDocument();
  expect(invoke).toHaveBeenLastCalledWith("update_check", { startup: false });
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(installCalls()).toHaveLength(0);
});

it("shows the manual check failure in its own element", async () => {
  render(<App />);
  await waitFor(() => expect(updateButton()).toBeEnabled());
  vi.mocked(invoke).mockRejectedValue("offline");
  await userEvent.click(updateButton());
  expect(await screen.findByText("Couldn't check for updates. Try again later.")).toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(installCalls()).toHaveLength(0);
});

it("shows the startup version, places the update banner above the current view, and requires consent", async () => {
  vi.mocked(invoke).mockResolvedValue(available);
  await renderAvailable();
  expect(within(document.querySelector("main > aside") as HTMLElement).getAllByRole("button")[0]).toHaveTextContent("Install and restart");
  expect(document.querySelector("main > aside")).toHaveTextContent("is available");
  expect(installCalls()).toHaveLength(0);
});

it("shows a manually found update without installing", async () => {
  render(<App />);
  await waitFor(() => expect(updateButton()).toBeEnabled());
  vi.mocked(invoke).mockResolvedValue(available);
  await userEvent.click(updateButton());
  expect(await screen.findByText("vectorAIz 0.0.3 is available")).toBeInTheDocument();
  expect(installCalls()).toHaveLength(0);
});

it("Later hides the banner for this launch, including after a manual check, without installing", async () => {
  vi.mocked(invoke).mockResolvedValue(available);
  await renderAvailable();
  await userEvent.click(screen.getByRole("button", { name: "Later" }));
  expect(screen.queryByText(/is available/)).not.toBeInTheDocument();
  await userEvent.click(updateButton());
  expect(screen.queryByText(/is available/)).not.toBeInTheDocument();
  expect(installCalls()).toHaveLength(0);
  cleanup();
  await renderAvailable();
  expect(installButton()).toBeEnabled();
});

it("installs exactly once after consent, streams progress, and disables other buttons", async () => {
  const pending = deferred();
  vi.mocked(invoke).mockImplementation(async (command, args) => {
    if (command === "update_check") return available;
    if (command === "update_install") {
      ((args as Record<string, unknown>).progress as { onmessage: (p: unknown) => void }).onmessage({ stage: "downloading", downloaded: 20, total: 100 });
      return pending.promise;
    }
  });
  await renderAvailable();
  expect(installCalls()).toHaveLength(0);
  await userEvent.click(installButton());
  expect(installCalls()).toHaveLength(1);
  expect(await screen.findByText("Downloading update… 20 / 100 bytes")).toBeInTheDocument();
  for (const button of screen.getAllByRole("button")) expect(button).toBeDisabled();
  await userEvent.click(installButton());
  expect(installCalls()).toHaveLength(1);
  const channel = (installCalls()[0][1] as Record<string, unknown>).progress as { onmessage: (p: unknown) => void };
  act(() => channel.onmessage({ stage: "installing" }));
  expect(screen.getByText("Installing update…")).toBeInTheDocument();
  await act(async () => pending.resolve(undefined));
  act(() => channel.onmessage({ stage: "downloading", downloaded: 50, total: 100 }));
  expect(screen.queryByText(/Downloading update…|Installing update…/)).not.toBeInTheDocument();
});

it.each(["Index folder", "Search", "Ask", "Run self-test"])("prevents installing while %s is running", async name => {
  const pending = deferred();
  vi.mocked(invoke).mockImplementation(async command => command === "update_check" ? available : pending.promise);
  await renderAvailable();
  if (name === "Search" || name === "Ask") await typeQuery();
  if (name === "Index folder") await userEvent.type(await pathField(), "/documents");
  await userEvent.click(controlView(name).getByRole("button", { name }));
  expect(installButton()).toBeDisabled();
  await userEvent.click(installButton());
  expect(installCalls()).toHaveLength(0);
  await act(async () => pending.resolve(name === "Ask" ? { text: "", citations: [] } : name === "Search" ? { hits: [], unavailable: [] } : {}));
  expect(installButton()).toBeEnabled();
});

it("prevents installing or duplicate checks while a manual check is pending", async () => {
  vi.mocked(invoke).mockResolvedValue(available);
  await renderAvailable();
  const pending = deferred();
  vi.mocked(invoke).mockImplementation(() => pending.promise);
  await userEvent.click(updateButton());
  expect(updateButton()).toBeDisabled();
  expect(installButton()).toBeDisabled();
  await userEvent.click(installButton());
  expect(installCalls()).toHaveLength(0);
  await act(async () => pending.resolve(available));
});

it.each([
  [{ detail: "bad signature", currentVersionUnchanged: true }, true],
  [{ detail: "failed to install the update and to restore the previous app, which was left at /backup", currentVersionUnchanged: false }, false],
  ["unexpected plugin failure", false],
])("shows install error %j separately and only makes a supported unchanged claim", async (failure, unchanged) => {
  vi.mocked(invoke).mockResolvedValue(available);
  await renderAvailable();
  vi.mocked(invoke).mockRejectedValue(failure);
  await userEvent.click(installButton());
  expect(await screen.findByText("The update could not be installed.")).toBeInTheDocument();
  expect(screen.getByText(typeof failure === "string" ? failure : failure.detail)).toBeInTheDocument();
  expect(!!screen.queryByText("Your current version is unchanged.")).toBe(unchanged);
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(installCalls()).toHaveLength(1);
  expect(updateButton()).toBeEnabled();
});

it("asks to check again when no Update is stored", async () => {
  vi.mocked(invoke).mockResolvedValue(available);
  await renderAvailable();
  vi.mocked(invoke).mockRejectedValue({ detail: "Check for updates again", checkAgain: true });
  await userEvent.click(installButton());
  expect(await screen.findByText("Check for updates again")).toBeInTheDocument();
  expect(installButton()).toBeDisabled();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  vi.mocked(invoke).mockResolvedValue(available);
  await userEvent.click(updateButton());
  expect(installButton()).toBeEnabled();
});

it("shows model pins and disables the pipeline without ever downloading on startup", async () => {
  modelsInvoke.mockResolvedValue(missingModels);
  render(<StrictMode><App /></StrictMode>);
  await typeQuery();
  expect(await at("Models").findByRole("region", {name: "Models"})).toHaveTextContent("Search model, 1 MB · Embedding model · MIT");
  expect(at("Search").getByText("Search model needed: download or import it first.")).toBeInTheDocument();
  for (const name of ["Index folder", "Search", "Ask"]) expect(controlView(name).getByRole("button", { name })).toBeDisabled();
  expect(modelsInvoke.mock.calls.map(([command]) => command)).toEqual(["models_status"]);
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});

it("shows model sources as plain text without navigating links", async () => {
  modelsInvoke.mockResolvedValue(missingModels);
  render(<App />);
  const panel = await at("Models").findByRole("region", {name: "Models"});
  expect(panel).toHaveTextContent(missingModels.files[0].source);
  expect(panel.querySelector("a[href]")).toBeNull();
});

it("downloads only on click, streams progress, cancels, clears failure progress and retries", async () => {
  const pending = deferred();
  let attempts = 0;
  modelsInvoke.mockImplementation(async (command, args) => {
    if (command === "models_status") return attempts > 1 ? readyModels : missingModels;
    if (command === "models_cancel") { pending.resolve(undefined); return; }
    if (command === "models_download") {
      attempts++;
      args.progress.onmessage({ file: "test.gguf", downloaded: 40, total: 100, attempt: attempts });
      if (attempts === 1) { await pending.promise; throw "Model acquisition cancelled"; }
    }
  });
  render(<App />);
  await typeQuery();
  await at("Models").findByRole("region", {name: "Models"});
  await userEvent.click(at("Models").getByRole("button", { name: /Download search model/ }));
  expect(await screen.findByText(/40 \/ 100 bytes/)).toBeInTheDocument();
  expect(at("Search").getByRole("button", { name: "Search" })).toBeDisabled();
  await userEvent.click(at("Models").getByRole("button", { name: "Cancel" }));
  expect(await screen.findByText("Model acquisition cancelled")).toBeInTheDocument();
  expect(screen.queryByText(/40 \/ 100 bytes/)).not.toBeInTheDocument();
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Needed");
  expect(screen.queryByText(/ · Downloading$/)).not.toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", { name: "Retry" }));
  await waitFor(() => expect(at("Search").getByRole("button", { name: "Search" })).toBeEnabled());
  expect(attempts).toBe(2);
});

it("imports the typed folder and displays each result without an alert", async () => {
  modelsInvoke.mockImplementation(async command => command === "models_status" ? missingModels : [
    { file: "test.gguf", result: "imported" }, { file: "chat.gguf", result: "missing" },
  ]);
  render(<App />);
  await at("Models").findByRole("region", {name: "Models"});
  await userEvent.click(at("Models").getByRole("button", { name: "Import from a folder" }));
  await userEvent.type(at("Models").getByLabelText("Model folder"), "/offline/models");
  await userEvent.click(at("Models").getByRole("button", { name: "Import models" }));
  expect(await screen.findByText("test.gguf: imported")).toBeInTheDocument();
  expect(screen.getByText("chat.gguf: missing")).toBeInTheDocument();
  expect(modelsInvoke).toHaveBeenCalledWith("models_import", { folder: "/offline/models" });
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});

it("offers a collapsed manual path with the folder picker and opens it on fallback", async () => {
  render(<App />);
  const library = at("Raw");
  const details = library.getByText("Enter a path instead").closest("details")!;
  expect(details.open).toBe(false);
  expect(library.getByLabelText("Folder")).toHaveAttribute("id", "library-folder");
  await userEvent.click(library.getByRole("button", { name: "Choose Folder…" }));
  await waitFor(() => expect(details.open).toBe(true));
});

it.each(["", "   "])("keeps Index disabled for Folder %j", async folder => {
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button", { name: "Search" })).toBeEnabled());
  expect(await pathField()).toHaveAttribute("placeholder", "Choose a folder to index");
  if (folder) await userEvent.type(await pathField(), folder);
  expect(at("Raw").getByRole("button", { name: "Index folder" })).toBeDisabled();
  await userEvent.click(at("Raw").getByRole("button", { name: "Index folder" }));
  expect(invoke.mock.calls.some(([command]) => command === "pipeline_index")).toBe(false);
});

it("indexes a manually entered library folder without file filters", async () => {
  render(<App />);
  const folder = await pathField();
  expect(folder).toHaveAttribute("id", "library-folder");
  await userEvent.type(folder, "/documents");
  await userEvent.click(at("Raw").getByRole("button", { name: "Index folder" }));
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("pipeline_index", {
    folder: "/documents", progress: expect.anything(), includeFiles: undefined, excludeFiles: undefined,
  }));
});

it("shows the folder and verification state when the catalog blocks indexing", async () => {
  invoke.mockImplementation(async command => {
    if (command === "pipeline_index") throw {
      error: "catalog_verification_failed",
      verification: { files: [{ path: "/clean/report.txt", disk_state: "modified_since_verification" }] },
    };
    return { available: false };
  });
  render(<App />);
  await userEvent.type(await pathField(), "/clean");
  await userEvent.click(at("Raw").getByRole("button", { name: "Index folder" }));
  const alert = await screen.findByText(/Verify folder in Manage Data/);
  expect(alert).toHaveTextContent("/clean/report.txt");
  expect(alert).toHaveTextContent("modified since verification");
  expect(alert).not.toHaveTextContent("[object Object]");
});

it("shows the final skipped-folder report when no files could be processed", async () => {
  const pending = deferred();
  invoke.mockImplementation(async command => command === "pipeline_index" ? pending.promise : { available: false });
  render(<App />);
  const library = at("Raw");
  await userEvent.type(await pathField(), "/source");
  await userEvent.click(library.getByRole("button", { name: "Index folder" }));
  const status = library.getByRole("status");
  expect(status).toHaveTextContent("Scanning…");
  await act(async () => pending.resolve({
    completed: 0, skipped: 0, failed: 1, total: 1, path: "",
    skipped_folders: [{ path: "/source/denied", reason: "permission denied", previously_indexed_removed: 12 }],
  }));
  expect(status).toHaveTextContent("0 indexed");
  expect(status).toHaveTextContent("Skipped 1 folder: /source/denied (permission denied) (12 previously indexed files removed from search)");
  expect(status).not.toHaveTextContent("Scanning…");
});

it("shows committed removals alongside an unfinished re-index alert", async () => {
  modelsInvoke.mockResolvedValue({...readyModels, last_indexed_folder: "/source"});
  invoke.mockImplementation(async command => {
    if (command === "pipeline_index") throw {
      message: "Re-index did not finish: 0 indexed, 1 skipped, 2 failed (1 infrastructure), 3 total; readable/scan.pdf: indexing infrastructure unavailable; re-index to retry",
      skipped_folders: [{ path: "/source/denied", reason: "permission denied", previously_indexed_removed: 1 }],
    };
    return { available: false };
  });
  render(<App />);
  const library = at("Raw");
  const index = library.getByRole("button", { name: "Index folder" });
  await waitFor(() => expect(index).toBeEnabled());
  await userEvent.click(index);

  const alert = await library.findByRole("alert");
  expect(alert).toHaveTextContent("1 infrastructure");
  expect(alert).toHaveTextContent("readable/scan.pdf: indexing infrastructure unavailable");
  expect(library.getByRole("status")).toHaveTextContent("Skipped 1 folder: /source/denied (permission denied) (1 previously indexed file removed from search)");
});

it.each([true, false])("shows a keyword search warning with semantic hits available = %s", async hasHits => {
  invoke.mockImplementation(async command => {
    if (command !== "pipeline_search") return { available: false };
    return {
      hits: hasHits ? [{ chunk: { chunk_id: "c", doc_id: "doc", page: 1, text: "Semantic match" }, score: 1 }] : [],
      unavailable: hasHits ? [] : ["document.txt"],
      lexical_degraded: true,
    };
  });
  render(<App />);
  await typeQuery();
  const askView = at("Search");
  await userEvent.click(askView.getByRole("button", { name: "Search" }));
  const notice = hasHits ? "Keyword search unavailable for some files; showing meaning-based results" : "Keyword search unavailable for some files";
  expect(await askView.findByText(notice)).toBeInTheDocument();
  expect(askView.getByText(hasHits ? "Semantic match" : "Unavailable for search: document.txt")).toBeInTheDocument();
});

it.each(["pipeline_index", "pipeline_search", "pipeline_ask"])("clears progress on %s error and places the only alert in the operation view", async command => {
  invoke.mockImplementation(async (name, args) => {
    if (name === command) {
      if (name === "pipeline_index") args.progress.onmessage({ completed: 0, failed: 0, skipped: 0, total: 20, path: "fixture.txt" });
      throw "Folder not found";
    }
    return { available: false };
  });
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button", { name: "Search" })).toBeEnabled());
  await userEvent.type(await pathField(), "/missing");
  const name = command === "pipeline_index" ? "Index folder" : command === "pipeline_search" ? "Search" : "Ask";
  await userEvent.click(controlView(name).getByRole("button", { name }));
  const alert = await screen.findByRole("alert");
  expect(alert).toHaveTextContent("Folder not found");
  expect(screen.getByRole("status")).not.toHaveTextContent("Scanning…");
  expect(alert.closest("section")).toHaveAccessibleName(command === "pipeline_index" ? "Folders" : "Search");
  expect(screen.getAllByRole("alert")).toHaveLength(1);
});


it.each([readyModels, missingModels])("shows only Checking models until the first status returns (%j)", async status => {
  const pending = deferred();
  modelsInvoke.mockReturnValue(pending.promise);
  render(<StrictMode><App /></StrictMode>);
  await typeQuery();
  const panel = at("Models").getByRole("region", {name: "Models"});
  expect(panel).toHaveTextContent("Checking models…");
  expect(within(panel).queryByRole("button")).not.toBeInTheDocument();
  expect(within(panel).queryByRole("list")).not.toBeInTheDocument();
  expect(at("Search").queryByText("Search model needed: download or import it first.")).not.toBeInTheDocument();
  await userEvent.type(await pathField(), "/docs");
  for (const name of ["Index folder", "Search", "Ask"]) expect(controlView(name).getByRole("button", { name })).toBeDisabled();
  expect(modelsInvoke).toHaveBeenCalledExactlyOnceWith("models_status", undefined);
  await act(async () => pending.resolve(status));
  expect(screen.queryByText("Checking models…")).not.toBeInTheDocument();
  expect(!!at("Search").queryByText("Search model needed: download or import it first.")).toBe(!status.ready);
});

it("offers retry after a startup status error without claiming models are missing", async () => {
  modelsInvoke.mockRejectedValue("Cannot read model files");
  render(<App />);
  expect(await at("Models").findByText("Cannot read model files")).toBeInTheDocument();
  expect(at("Search").queryByText("Search model needed: download or import it first.")).not.toBeInTheDocument();
  expect(at("Models").getByRole("button", { name: "Retry" })).toBeEnabled();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  modelsInvoke.mockResolvedValue(readyModels);
  await userEvent.click(screen.getByRole("button", { name: "Retry" }));
  expect(screen.queryByRole("complementary", {name:"Models"})).not.toBeInTheDocument();
});

it("keeps Channel download states across models_changed until acquisition ends", async () => {
  const pending = deferred();
  const status = { ready: false, files: [missingModels.files[0], { ...missingModels.files[0], name: "Chat model", file: "chat.gguf", verified: true }] };
  modelsInvoke.mockImplementation(async command => command === "models_status" ? status : pending.promise);
  render(<App />);
  await at("Models").findByText(/Embedding model/);
  await userEvent.click(at("Models").getByRole("button", { name: /Download search model/ }));
  const channel = modelsInvoke.mock.calls.find(([command]) => command === "models_download")![1].progress;
  const send = (file: string, downloaded: number) => act(() => channel.onmessage({ file, downloaded, total: 100, attempt: 1 }));
  send("test.gguf", 40);
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Downloading");
  await act(async () => { modelEvents.callback?.(); });
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Downloading");
  send("test.gguf", 100);
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Downloaded");
  expect(modelsInvoke.mock.calls.filter(([command]) => command === "models_status")).toHaveLength(2);
  await act(async () => pending.resolve(undefined));
  expect(modelsInvoke.mock.calls.filter(([command]) => command === "models_status")).toHaveLength(3);
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Needed");
});

it("closes the Models panel after a ready import and shows one plain success line", async () => {
  modelsInvoke.mockResolvedValue(missingModels);
  render(<App />);
  await typeQuery();
  await at("Models").findByText(/Embedding model/);
  await userEvent.click(at("Models").getByRole("button", { name: "Import from a folder" }));
  await userEvent.type(at("Models").getByLabelText("Model folder"), "/offline/models");
  modelsInvoke.mockImplementation(async command => command === "models_status" ? readyModels : [{ file: "test.gguf", result: "imported" }]);
  await userEvent.click(at("Models").getByRole("button", { name: "Import models" }));
  expect(await screen.findByText("Models imported and verified.")).toBeInTheDocument();
  expect(screen.getAllByText("Models imported and verified.")).toHaveLength(1);
  expect(screen.queryByRole("complementary", {name:"Models"})).not.toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(at("Search").getByRole("button", { name: "Search" })).toBeEnabled();
});

it.each(["Index folder", "Search", "Ask"])("keeps the self-test label while %s runs", async name => {
  const pending = deferred();
  invoke.mockImplementation(async command => command === "update_check" ? { available: false } : pending.promise);
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button", { name: "Search" })).toBeEnabled());
  await userEvent.type(await pathField(), "/docs");
  await userEvent.click(controlView(name).getByRole("button", { name }));
  expect(at("Diagnostics").getByRole("button", { name: "Run self-test" })).toBeDisabled();
  expect(screen.queryByRole("button", { name: "Running…" })).not.toBeInTheDocument();
  await act(async () => pending.resolve(name === "Ask" ? { text: "", citations: [] } : name === "Search" ? { hits: [], unavailable: [] } : {}));
});

it.each(["lighthouse.txt", undefined, null, ""])("renders filenames or the ID fallback in both hits and citations (%j)", async file_name => {
  invoke.mockImplementation(async command => {
    if (command === "pipeline_search") return { hits: [{ file_name, chunk: { chunk_id: "chunk", doc_id: "1234567890", page: 2, text: "lighthouse" }, score: 1 }], unavailable: [] };
    if (command === "pipeline_ask") return { kind: "answer", text: "Answer [1]", citations: [{ file_name, number: 1, doc_id: "1234567890", page: 2 }] };
    return { available: false };
  });
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button", { name: "Search" })).toBeEnabled());
  await userEvent.click(at("Search").getByRole("button", { name: "Search" }));
  const label = `${file_name || "Document 12345678"} · Page 2`;
  expect(screen.getByRole("heading", {name: label.replace(" · ", " ")})).toBeInTheDocument();
  await userEvent.click(at("Search").getByRole("button", { name: "Ask" }));
  expect(screen.queryByRole("heading", {name: label.replace(" · ", " ")})).not.toBeInTheDocument();
  expect(screen.getByText(`[1] ${label}`)).toBeInTheDocument();
});

it.each([["Search", false], ["Ask", false], ["Ask", true]] as const)("shows busy text for %s and clears it on success (stream: %s)", async (name, stream) => {
  const pending = deferred();
  invoke.mockImplementation(async command => command === "update_check" ? { available: false } : pending.promise);
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(controlView(name).getByRole("button", { name })).toBeEnabled());
  await userEvent.click(controlView(name).getByRole("button", { name }));
  expect(screen.getByRole("status")).toHaveTextContent(name === "Search" ? "Searching…" : "Thinking…");
  if (stream) {
    const channel = invoke.mock.calls.find(([command]) => command === "pipeline_ask")![1].tokens;
    act(() => channel.onmessage(""));
    expect(screen.getByRole("status")).toHaveTextContent("Thinking…");
    act(() => channel.onmessage("First token"));
    expect(screen.getByRole("status")).toBeEmptyDOMElement();
    expect(screen.getByText("First token")).toBeInTheDocument();
  }
  await act(async () => pending.resolve(name === "Ask" ? { text: "Done", citations: [] } : { hits: [], unavailable: [] }));
  expect(screen.getByRole("status")).toBeEmptyDOMElement();
});

it.each(["Search", "Ask"])("clears busy text when %s fails before any result or token", async name => {
  let reject!: (error: string) => void;
  const pending = new Promise((_, fail) => { reject = fail; });
  invoke.mockImplementation(async command => command === "update_check" ? { available: false } : pending);
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(controlView(name).getByRole("button", { name })).toBeEnabled());
  await userEvent.click(controlView(name).getByRole("button", { name }));
  expect(screen.getByRole("status")).toHaveTextContent(name === "Search" ? "Searching…" : "Thinking…");
  await act(async () => reject("Query failed"));
  expect(await screen.findByRole("alert")).toHaveTextContent("Query failed");
  expect(screen.getByRole("status")).toBeEmptyDOMElement();
});


it("refreshes status and clears Channel labels when acquisition is cancelled", async () => {
  const pending = deferred();
  const status = { ready: false, files: [missingModels.files[0], { ...missingModels.files[0], name: "Chat model", file: "chat.gguf" }] };
  let attempts = 0;
  modelsInvoke.mockImplementation(async (command, args) => {
    if (command === "models_status") return status;
    if (command === "models_cancel") { pending.resolve(undefined); return; }
    if (command === "models_download" && ++attempts === 1) {
      args.progress.onmessage({ file: "test.gguf", downloaded: 100, total: 100, attempt: 1 });
      args.progress.onmessage({ file: "chat.gguf", downloaded: 20, total: 100, attempt: 1 });
      await pending.promise;
      throw "Model acquisition cancelled";
    }
  });
  render(<App />);
  await at("Models").findByText(/Embedding model/);
  await userEvent.click(at("Models").getByRole("button", { name: /Download search model/ }));
  await userEvent.click(screen.getByRole("button", { name: "Cancel" }));
  await screen.findByText("Model acquisition cancelled");
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Needed");
  expect(screen.queryByText(/Chat model/)).not.toBeInTheDocument();
  expect(screen.queryByText(/ · Downloading$/)).not.toBeInTheDocument();
  expect(modelsInvoke.mock.calls.filter(([command]) => command === "models_status")).toHaveLength(2);
  await userEvent.click(screen.getByRole("button", { name: "Retry" }));
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Needed");
  expect(modelsInvoke.mock.calls.filter(([command]) => command === "models_status")).toHaveLength(3);
});

it.each([false, true])("recovers from import rejection/cancellation (cancel=%s)", async cancel => {
  const pending = deferred();
  let attempts = 0;
  modelsInvoke.mockImplementation(async command => {
    if (command === "models_status") return attempts > 1 ? readyModels : missingModels;
    if (command === "models_cancel") { pending.resolve(undefined); return; }
    if (command === "models_import") {
      if (++attempts === 1) {
        await pending.promise;
        throw cancel ? "Model acquisition cancelled" : "Import failed";
      }
      return [{ file: "test.gguf", result: "imported" }];
    }
  });
  render(<App />);
  await typeQuery();
  await at("Models").findByText(/Embedding model/);
  await userEvent.click(at("Models").getByRole("button", { name: "Import from a folder" }));
  await userEvent.type(at("Models").getByLabelText("Model folder"), "/offline/models");
  await userEvent.click(at("Models").getByRole("button", { name: "Import models" }));
  expect(at("Models").getByRole("button", { name: "Import models" })).toBeDisabled();
  expect(at("Search").getByRole("button", { name: "Search" })).toBeDisabled();
  if (cancel) await userEvent.click(at("Models").getByRole("button", { name: "Cancel" }));
  else await act(async () => pending.resolve(undefined));
  await at("Models").findByText(cancel ? "Model acquisition cancelled" : "Import failed");
  expect(screen.queryByRole("button", { name: "Cancel" })).not.toBeInTheDocument();
  expect(at("Models").getByRole("button", { name: "Import models" })).toBeEnabled();
  expect(at("Models").getByLabelText("Model folder")).toHaveValue("/offline/models");
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Needed");
  expect(screen.queryByText("Models imported and verified.")).not.toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", { name: "Retry" }));
  await screen.findByText("Models imported and verified.");
  expect(at("Search").getByRole("button", { name: "Search" })).toBeEnabled();
  expect(modelsInvoke.mock.calls.filter(([command]) => command === "models_import")).toHaveLength(2);
});

it("clears Channel labels at acquisition end even when its status refresh fails", async () => {
  let checks = 0;
  modelsInvoke.mockImplementation(async (command, args) => {
    if (command === "models_status") {
      if (++checks === 2) throw "Status refresh failed";
      return missingModels;
    }
    if (command === "models_download") {
      args.progress.onmessage({ file: "test.gguf", downloaded: 100, total: 100, attempt: 1 });
    }
  });
  render(<App />);
  await at("Models").findByText(/Embedding model/);
  await userEvent.click(at("Models").getByRole("button", { name: /Download search model/ }));
  await screen.findByText("Status refresh failed");
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Needed");
  expect(screen.queryByText(/ · Downloading$/)).not.toBeInTheDocument();
  expect(screen.queryByText(/100 \/ 100 bytes/)).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Cancel" })).not.toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", { name: "Retry" }));
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Needed");
  expect(screen.queryByText("Status refresh failed")).not.toBeInTheDocument();
  expect(checks).toBe(4);
});

it.each(["Search", "Ask"])("clears the previous result when %s starts, before it completes", async name => {
  const pending = deferred();
  let next = false;
  invoke.mockImplementation(async command => {
    if (command === "update_check") return { available: false };
    if (next) return pending.promise;
    if (command === "pipeline_search") return { hits: [{ chunk: { chunk_id: "c", doc_id: "doc", page: 1, text: "Previous search hit" }, score: 1 }], unavailable: [] };
    if (command === "pipeline_ask") return { kind: "answer", text: "Previous answer", citations: [{ number: 1, doc_id: "doc", page: 1, file_name: "Previous source.txt" }] };
  });
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(controlView(name).getByRole("button", { name })).toBeEnabled());
  await userEvent.click(screen.getByRole("button", { name: name === "Search" ? "Ask" : "Search" }));
  expect(await screen.findByText(name === "Search" ? "Previous answer" : "Previous search hit")).toBeInTheDocument();
  next = true;
  await userEvent.click(controlView(name).getByRole("button", { name }));
  expect(screen.queryByText("Previous answer")).not.toBeInTheDocument();
  expect(screen.queryByText(/Previous source.txt/)).not.toBeInTheDocument();
  expect(screen.queryByText("Previous search hit")).not.toBeInTheDocument();
  expect(controlView(name).getByRole("button", { name })).toBeDisabled();
  await act(async () => pending.resolve(name === "Ask" ? { text: "No indexed sources answer this question.", citations: [] } : { hits: [], unavailable: [] }));
  expect(screen.queryByText(/Previous source.txt/)).not.toBeInTheDocument();
});

it.each(["Ask", "Search"])("clears the previous %s result when Index folder starts, before it completes", async name => {
  const pending = deferred();
  invoke.mockImplementation(async command => {
    if (command === "pipeline_index") return pending.promise;
    if (command === "pipeline_search") return { hits: [{ chunk: { chunk_id: "c", doc_id: "doc", page: 1, text: "Previous search hit" }, score: 1 }], unavailable: [] };
    if (command === "pipeline_ask") return { kind: "answer", text: "Previous answer", citations: [{ number: 1, doc_id: "doc", page: 1, file_name: "Previous source.txt" }] };
    return { available: false };
  });
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(controlView(name).getByRole("button", { name })).toBeEnabled());
  await userEvent.click(controlView(name).getByRole("button", { name }));
  expect(await screen.findByText(name === "Ask" ? "Previous answer" : "Previous search hit")).toBeInTheDocument();
  if (name === "Ask") expect(screen.getByText(/Previous source.txt/)).toBeInTheDocument();
  await userEvent.type(await pathField(), "/documents");
  await userEvent.click(at("Raw").getByRole("button", { name: "Index folder" }));
  expect(screen.getByRole("status")).toHaveTextContent("Scanning…");
  expect(at("Raw").getByRole("button", { name: "Index folder" })).toBeDisabled();
  expect(screen.queryByText("Previous answer")).not.toBeInTheDocument();
  expect(screen.queryByText(/Previous source.txt/)).not.toBeInTheDocument();
  expect(screen.queryByText("Previous search hit")).not.toBeInTheDocument();
  await act(async () => pending.resolve(undefined));
});

it("ignores settled Ask tokens while Search runs and after its results arrive", async () => {
  const askPending = deferred();
  const searchPending = deferred();
  invoke.mockImplementation(async command => {
    if (command === "pipeline_ask") return askPending.promise;
    if (command === "pipeline_search") return searchPending.promise;
    return { available: false };
  });
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button", { name: "Ask" })).toBeEnabled());
  await userEvent.click(at("Search").getByRole("button", { name: "Ask" }));
  const channel = invoke.mock.calls.find(([command]) => command === "pipeline_ask")![1].tokens;
  await act(async () => askPending.resolve({ kind: "answer", text: "Completed answer", citations: [{ number: 1, doc_id: "doc", page: 1, file_name: "Old source.txt" }] }));
  const answer = screen.getByText("Completed answer");
  await userEvent.click(at("Search").getByRole("button", { name: "Search" }));
  expect(answer).not.toBeInTheDocument();
  expect(screen.queryByText(/Old source.txt/)).not.toBeInTheDocument();
  act(() => channel.onmessage("Late Ask token"));
  expect(answer).not.toBeInTheDocument();
  expect(screen.getByRole("status")).toHaveTextContent("Searching…");
  expect(at("Search").getByRole("button", { name: "Search" })).toBeDisabled();
  await act(async () => searchPending.resolve({ hits: [{ chunk: { chunk_id: "new", doc_id: "doc", page: 2, text: "New search result" }, score: 1 }], unavailable: ["Unavailable.txt"] }));
  expect(screen.getByText("New search result")).toBeInTheDocument();
  expect(screen.getByText("Unavailable for search: Unavailable.txt")).toBeInTheDocument();
  expect(screen.getByRole("status")).not.toHaveTextContent("Searching…");
  expect(answer).not.toBeInTheDocument();
  expect(at("Search").getByRole("button", { name: "Search" })).toBeEnabled();
});


it("offers only the search model on first run", async () => {
  modelsInvoke.mockResolvedValue({ready: false, files: [
    {name: "bge-m3", file: "embedding.gguf", size: 634553760, license: "MIT", source: "embedding-source", verified: false},
    {name: "qwen3-4b-instruct-2507", file: "chat.gguf", size: 2497280448, license: "Apache-2.0", source: "chat-source", verified: false}
  ]});
  render(<App />);
  expect(await at("Models").findByText(/Search model, 635 MB/)).toBeInTheDocument();
  expect(screen.queryByText(/qwen3-4b-instruct-2507/)).not.toBeInTheDocument();
  expect(at("Models").getByRole("button", {name: /Download search model/})).toHaveTextContent("635 MB");
});

it("disables Search and Ask on a recipe mismatch at launch", async () => {
  modelsInvoke.mockResolvedValue({...readyModels, needs_reindex: true});
  render(<App />);
  await typeQuery();
  expect(await screen.findByRole("alert")).toHaveTextContent("Your library needs re-indexing for the new search model");
  expect(at("Search").getByRole("button", {name: "Search"})).toBeDisabled();
  expect(at("Search").getByRole("button", {name: "Ask"})).toBeDisabled();
  expect(invoke.mock.calls.some(([command]) => command === "pipeline_search" || command === "pipeline_ask")).toBe(false);
});

it("prefills Re-index and enables search after the recipe switch", async () => {
  modelsInvoke.mockResolvedValueOnce({...readyModels, needs_reindex: true, last_indexed_folder: "/previous/documents"})
    .mockResolvedValue({...readyModels, needs_reindex: false});
  render(<App />);
  await typeQuery();
  const button = await at("Raw").findByRole("button", {name: "Re-index"});
  expect(await pathField()).toHaveValue("/previous/documents");
  await userEvent.click(button);
  await waitFor(() => expect(at("Search").getByRole("button", {name: "Search"})).toBeEnabled());
  expect(invoke.mock.calls.some(([command, args]) => command === "pipeline_index" && args?.folder === "/previous/documents")).toBe(true);
});

it("asks for a folder when Re-index has no known source", async () => {
  modelsInvoke.mockResolvedValue({...readyModels, needs_reindex: true});
  render(<App />);
  expect(await at("Raw").findByRole("button", {name: "Re-index"})).toBeDisabled();
  expect(await pathField()).toHaveValue("");
});

it("keeps Search disabled when Re-index is cancelled", async () => {
  modelsInvoke.mockResolvedValue({...readyModels, needs_reindex: true, last_indexed_folder: "/previous/documents"});
  const pending = deferred();
  invoke.mockImplementation((command: string) => command === "pipeline_index" ? pending.promise : Promise.resolve({available: false}));
  render(<App />);
  await typeQuery();
  await userEvent.click(await at("Raw").findByRole("button", {name: "Re-index"}));
  await userEvent.click(at("Raw").getByRole("button", {name: "Cancel indexing"}));
  expect(modelsInvoke.mock.calls.some(([command]) => command === "models_cancel")).toBe(true);
  await act(async () => pending.resolve(Promise.reject("Indexing cancelled; Re-index to resume")));
  expect(at("Search").getByRole("button", {name: "Search"})).toBeDisabled();
  expect(at("Search").getByRole("button", {name: "Ask"})).toBeDisabled();
  expect(at("Raw").getByRole("button", {name: "Re-index"})).toBeEnabled();
});

it.each([true, false])("reports unfinished Re-index with counts and allows retry while Search stays disabled (backend counts=%s)", async backendCounts => {
  modelsInvoke.mockResolvedValue({...readyModels, needs_reindex: true, last_indexed_folder: "/documents"});
  invoke.mockImplementation(async (command, args) => {
    if (command === "pipeline_index") {
      args.progress.onmessage({completed: 1, skipped: 0, failed: 1, total: 2, path: "file.pdf"});
      throw backendCounts ? "Re-index did not finish: 1 indexed, 0 skipped, 1 failed (1 infrastructure), 2 total; file.pdf: PDFium asset missing; Re-index to resume" : "file.pdf: PDFium asset missing";
    }
    return {available: false};
  });
  render(<App />);
  await typeQuery();
  await userEvent.click(await at("Raw").findByRole("button", {name: "Re-index"}));
  const error = await screen.findByText(/Re-index did not finish: 1 indexed, 0 skipped, 1 failed/);
  expect(error).toHaveTextContent("file.pdf: PDFium asset missing");
  expect(error.textContent?.match(/Re-index did not finish/g)).toHaveLength(1);
  expect(at("Search").getByRole("button", {name: "Search"})).toBeDisabled();
  expect(at("Search").getByRole("button", {name: "Ask"})).toBeDisabled();
  expect(at("Raw").getByRole("button", {name: "Re-index"})).toBeEnabled();
});

it.each(["durability", "generation cleanup"])("shows a published index warning and refreshes the selected library after %s failure", async step => {
  modelsInvoke.mockResolvedValueOnce({...readyModels, needs_reindex: true, last_indexed_folder: "/previous"})
    .mockResolvedValue({...readyModels, needs_reindex: false, last_indexed_folder: "/published"});
  const message = `Index published; ${step} step must be retried`;
  invoke.mockImplementation(async command => {
    if (command === "pipeline_index") throw message;
    return {available: false};
  });
  render(<App />);
  await typeQuery();
  await userEvent.click(await at("Raw").findByRole("button", {name: "Re-index"}));
  expect(await screen.findByText(message)).toBeInTheDocument();
  expect(screen.queryByText(/Re-index did not finish/)).not.toBeInTheDocument();
  await waitFor(() => expect(at("Search").getByRole("button", {name: "Search"})).toBeEnabled());
});

it("reports setup failure without invented zero counts", async () => {
  modelsInvoke.mockResolvedValue({...readyModels, needs_reindex: true, last_indexed_folder: "/documents"});
  invoke.mockImplementation(async command => {
    if (command === "pipeline_index") throw "engine load failed";
    return {available: false};
  });
  render(<App />);
  await userEvent.click(await at("Raw").findByRole("button", {name: "Re-index"}));
  expect(await screen.findByText("Re-index did not finish: engine load failed")).toBeInTheDocument();
  expect(screen.queryByText(/0 indexed/)).not.toBeInTheDocument();
});

it("shows checking and verified download stages and a completion message", async () => {
  const pending = deferred();
  modelsInvoke.mockImplementation(async command => command === "models_status" ? missingModels : pending.promise);
  render(<App />);
  await at("Models").findByText(/Embedding model/);
  await userEvent.click(at("Models").getByRole("button", { name: /Download search model/ }));
  const channel = modelsInvoke.mock.calls.find(([command]) => command === "models_download")![1].progress;
  act(() => channel.onmessage({file: "test.gguf", stage: "checking"}));
  expect(screen.getByText("Checking test.gguf…")).toBeInTheDocument();
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Checking…");
  act(() => channel.onmessage({file: "test.gguf", stage: "verified"}));
  expect(screen.getByText(/Embedding model/)).toHaveTextContent("Verified");
  modelsInvoke.mockResolvedValue(readyModels);
  await act(async () => pending.resolve(undefined));
  expect(await screen.findByText("Models downloaded and verified.")).toBeInTheDocument();
  expect(screen.queryByRole("complementary", {name:"Models"})).not.toBeInTheDocument();
});

const answerPin = {name:"Small local model", file:"answer.gguf", sha256:"small",size:2_000_000_000,license:"Apache-2.0",source:"fixture",verified:true,installed_bytes:2_000_000_000};
const answerTier = {tier_index:0,min_ram_gb:0,pin:answerPin,memory:{bytes:4_000_000_000,measured:false,source:null}};
it("renders both answer paths for no_answer without a failure", async () => {
  cloudInvoke.mockResolvedValue({...apiReady, default:null, api_key:{...apiReady.api_key,enabled:false,key_present:false}});
  modelsInvoke.mockResolvedValue({...readyModels, answer:{state:"none"},offer:[answerTier]});
  invoke.mockImplementation(async command => command === "pipeline_ask" ? {kind:"no_answer"} : {available:false});
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button", {name:"Ask"})).toBeEnabled());
  await userEvent.click(at("Search").getByRole("button", {name:"Ask"}));
  expect(await at("Models").findByText("Get written answers on this computer.")).toBeInTheDocument();
  expect(screen.getAllByText(/uses about 4.0 GB of memory \(estimate\)/).every(element => element.textContent?.includes("Works offline. Search keeps working without it."))).toBe(true);
  expect(screen.getAllByText("Disk space needed: 2.2 GB").length).toBeGreaterThan(0);
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  at("Settings");
  expect(screen.getByText("With your API key.")).toBeInTheDocument();
  expect(screen.getByRole("heading", {name:"Claude Desktop", level:3})).toBeInTheDocument();
});

it.each(["downloading","checking","paused","failed"])("keeps Search and the active answer usable during target %s", async state => {
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:answerPin},target:{pin:{...answerPin,sha256:"new"},state},offer:[answerTier]});
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button",{name:"Search"})).toBeEnabled());
  expect(at("Search").getByRole("button",{name:"Ask"})).toBeEnabled();
});

it("refreshes background checking from models_changed without polling", async () => {
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"checking",pin:answerPin}});
  render(<App />);
  await typeQuery();
  expect(await at("Models").findByText("Checking your answer model")).toBeInTheDocument();
  expect(at("Search").getByRole("button",{name:"Search"})).toBeEnabled();
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:answerPin}});
  await act(async () => { modelEvents.callback?.(); });
  await waitFor(() => expect(screen.queryByText("Checking your answer model")).not.toBeInTheDocument());
  expect(modelsInvoke.mock.calls.filter(([command]) => command === "models_status")).toHaveLength(2);
});

it("sends only the transfer cancel while adding answers and keeps Search enabled", async () => {
  cloudInvoke.mockResolvedValue({...apiReady, default:null, api_key:{...apiReady.api_key,enabled:false,key_present:false}});
  const pending = deferred();
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"none"},offer:[answerTier]});
  invoke.mockImplementation(command => command === "pipeline_ask" ? Promise.resolve({kind:"no_answer"}) : command === "answer_add" ? pending.promise : Promise.resolve({available:false}));
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button",{name:"Ask"})).toBeEnabled());
  await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));
  await userEvent.click(await at("Models").findByRole("button",{name:/^Add answer model · /}));
  expect(at("Search").getByRole("button",{name:"Search"})).toBeEnabled();
  expect(at("Search").getByRole("button",{name:"Ask"})).toBeEnabled();
  await userEvent.click(at("Models").getByRole("button",{name:"Cancel"}));
  expect(modelsInvoke).toHaveBeenCalledWith("models_cancel",{kind:"transfer"});
  await act(async () => pending.resolve(undefined));
});

it("keeps import failures visible while the verified search model remains usable", async () => {
  modelsInvoke.mockImplementation(async command => command === "models_status" ? readyModels : [{file:"answer.gguf",result:"sha256 mismatch"}]);
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button",{name:"Search"})).toBeEnabled());
  await userEvent.click(at("Models").getByRole("button",{name:"Import from a folder"}));
  await userEvent.type(at("Models").getByLabelText("Model folder"),"/offline/models");
  await userEvent.click(at("Models").getByRole("button",{name:"Import models"}));
  expect(await screen.findByText("answer.gguf: sha256 mismatch")).toBeInTheDocument();
  expect(at("Search").getByRole("button",{name:"Search"})).toBeEnabled();
  expect(at("Search").getByRole("button",{name:"Ask"})).toBeEnabled();
  expect(screen.queryByText("Models imported and verified.")).not.toBeInTheDocument();
});

it.each(["ready", "failed"])("clears checking Ask state when models_changed reports %s", async state => {
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"checking",pin:answerPin}});
  invoke.mockImplementation(async command => command === "pipeline_ask" ? {kind:"checking"} : {available:false});
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button",{name:"Ask"})).toBeEnabled());
  await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));
  expect(at("Models").getAllByText("Checking your answer model")).toHaveLength(1);
  expect(at("Search").getByRole("button",{name:"Search"})).toBeEnabled();
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state,pin:answerPin}});
  await act(async () => { modelEvents.callback?.(); });
  await waitFor(() => expect(screen.queryByText("Checking your answer model")).not.toBeInTheDocument());
  if (state === "failed") expect(at("Models").getByText(/Your answer model could not be checked/)).toBeInTheDocument();
});

it("shows Checking during a cold Ask when verification could not be recorded", async () => {
  const pending = deferred();
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:answerPin},files:[{...answerPin,verified:false}]});
  invoke.mockImplementation(command => command === "pipeline_ask" ? pending.promise : Promise.resolve({available:false}));
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button",{name:"Ask"})).toBeEnabled());
  await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));
  expect(screen.getByRole("status")).toHaveTextContent("Checking your answer model");
  await act(async () => pending.resolve({kind:"answer",text:"Thirty days [1].",citations:[{number:1,doc_id:"doc",page:1}]}));
  expect(screen.getByRole("status")).not.toHaveTextContent("Checking your answer model");
  expect(screen.getByText("Thirty days [1].")).toBeInTheDocument();
});


it("offers every eligible tier largest first and adds Qwen3-4B directly on a search-only 64 GiB PC", async () => {
  cloudInvoke.mockResolvedValue({...apiReady, default:null, api_key:{...apiReady.api_key,enabled:false,key_present:false}});
  const small = {...answerTier, pin:{...answerPin,name:"Qwen3-4B"}};
  const medium = {...answerTier,tier_index:1,min_ram_gb:16,pin:{...answerPin,name:"Ministral 3 8B",size:5_000_000_000},memory:{bytes:12_000_000_000,measured:false,source:null}};
  const large = {...answerTier,tier_index:2,min_ram_gb:64,pin:{...answerPin,name:"Qwen3.6",size:20_000_000_000},memory:{bytes:39_000_000_000,measured:true,source:"measured"}};
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"none"},ram_bytes:64 * 2**30,offer:[small,medium,large]});
  invoke.mockImplementation(async command => command === "pipeline_ask" ? {kind:"no_answer"} : {available:false});
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button",{name:"Ask"})).toBeEnabled());
  await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));
  const buttons = await at("Models").findAllByRole("button",{name:/^Add answer model · /});
  expect(buttons).toHaveLength(3);
  expect(buttons.map(button => button.parentElement?.textContent)).toEqual([
    expect.stringContaining("Qwen3.6"),expect.stringContaining("Ministral 3 8B"),expect.stringContaining("Qwen3-4B")
  ]);
  for (const button of buttons) {
    expect(button.parentElement).toHaveTextContent("Disk space needed:");
    expect(button.parentElement).toHaveTextContent("of memory");
  }
  await userEvent.click(buttons[2]);
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("answer_add",{tierIndex:0}));
  expect(invoke.mock.calls.filter(([command]) => command === "answer_add")).toEqual([["answer_add",{tierIndex:0}]]);
});

it("refreshes a rejected answer_switch and re-enables model controls", async () => {
  let reject!: (cause: unknown) => void;
  const pending = {promise:new Promise((_, fail) => {reject = fail;}),reject:(cause: unknown) => reject(cause)};
  const initial = {...readyModels,files:[{...answerPin,verified:true,installed_bytes:answerPin.size}],answer:{state:"ready",pin:{...answerPin,sha256:"larger",size:8_000_000_000}},offer:[answerTier]};
  modelsInvoke.mockResolvedValue(initial);
  invoke.mockImplementation(command => command === "answer_switch" ? pending.promise : Promise.resolve({available:false}));
  render(<App />);
  await userEvent.click(await at("Models").findByRole("button",{name:"Use a smaller model"}));
  await userEvent.click(at("Models").getByRole("button",{name:"Switch to Small local model"}));
  modelsInvoke.mockResolvedValue({...initial,target:{pin:answerPin,state:"verified"}});
  await act(async () => { modelEvents.callback?.(); });
  expect(at("Models").getByRole("button",{name:"Turn off"})).toBeDisabled();
  modelsInvoke.mockResolvedValue(initial);
  await act(async () => pending.reject("Switch cancelled"));
  expect(await screen.findByText("Switch cancelled")).toBeInTheDocument();
  expect(at("Models").getByRole("button",{name:"Turn off"})).toBeEnabled();
  expect(at("Models").getByRole("button",{name:"Switch to Small local model"})).toBeEnabled();
  expect(at("Models").getByRole("button",{name:"Import from a folder"})).toBeEnabled();
});

it("shows installed RAM as 48 GB in the large-model warning", async () => {
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:{...answerPin,name:"qwen3.6-35b-a3b"}},ram_bytes:48 * 2**30,offer:[answerTier]});
  render(<App />);
  expect(await at("Models").findByText("This model uses about 39 GB of memory on a Mac with 48 GB. A smaller model is available.")).toBeInTheDocument();
});


it.each(["downloading", "checking"])("polls %s progress at most every 500 ms and stops for idle targets", async (state) => {
  modelsInvoke.mockResolvedValue({...readyModels,target:{pin:answerPin,state}});
  vi.useFakeTimers();
  try {
    await act(async () => { render(<App />); });
    const checks = () => modelsInvoke.mock.calls.filter(([command]) => command === "models_status").length;
    const initial = checks();
    await act(async () => { await vi.advanceTimersByTimeAsync(499); });
    expect(checks()).toBe(initial);
    await act(async () => { await vi.advanceTimersByTimeAsync(1); });
    expect(checks()).toBe(initial + 1);
    await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
    expect(checks()).toBe(initial + 3);
    for (const idle of ["paused", "failed", "verified", undefined]) {
      modelsInvoke.mockResolvedValue({...readyModels, target: idle ? {pin:answerPin,state:idle} : undefined});
      await act(async () => { modelEvents.callback?.(); });
      const stopped = checks();
      await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
      expect(checks()).toBe(stopped);
    }
  } finally { vi.useRealTimers(); }
});

const apiReady = {default:"api_key",api_key:{enabled:true,provider:"anthropic",key_present:true,key_last4:"1234"},consent_current:true,cleanup_pending:false};
it("shows both answer paths and the ChatGPT explanation before setup", async () => {
 cloudInvoke.mockResolvedValue({...apiReady,default:null,api_key:{enabled:false,provider:null,key_present:false,key_last4:null}});
 render(<App />); at("Search");
 expect(await screen.findByText("How should vectorAIz write answers?")).toBeInTheDocument();
 expect(screen.getByText("On this computer.")).toBeInTheDocument();
 expect(screen.getByText("With your API key.")).toBeInTheDocument();
 expect(screen.getByText(/Using ChatGPT\?/)).toHaveTextContent("Use an OpenAI API key instead.");
 expect(invoke.mock.calls.some(([c])=>c==="pipeline_ask")).toBe(false);
});
it("requires disclosure, masks the key and clears it after checking", async () => {
 const fresh={...apiReady,default:null,api_key:{enabled:false,provider:null,key_present:false,key_last4:null},consent_current:false};
 const pending=deferred();
 cloudInvoke.mockImplementation(async command => {
  if(command==="cloud_status") return fresh;
  if(command==="api_key_disclosure") return {version:"current",strings:["Use your Anthropic API key","Question and matching passages go to Anthropic.","Billed to your account.","You can stop in Settings.","Use Anthropic","Cancel"]};
  if(command==="api_key_confirm") return fresh;
  if(command==="api_key_set") return pending.promise;
 });
 render(<App />); at("Search");await screen.findByText("How should vectorAIz write answers?");
 await userEvent.click(within(screen.getByRole("complementary",{name:"How should vectorAIz write answers?"})).getByRole("button",{name:"Set up"}));
 expect(await screen.findByText("Question and matching passages go to Anthropic.")).toBeInTheDocument();expect(screen.queryByLabelText("API key")).not.toBeInTheDocument();
 await userEvent.click(screen.getByRole("button",{name:"Use Anthropic"}));
 const field=await screen.findByLabelText("API key");expect(field).toHaveAttribute("type","password");expect(field).toHaveAttribute("autocomplete","off");
 await userEvent.type(field,"sk-test-1234");await userEvent.click(screen.getByRole("button",{name:"Check and save key"}));expect(await screen.findByText("Checking your key")).toBeInTheDocument();
 await act(async()=>pending.resolve({kind:"cloud_error",message:"That key was not accepted."}));await waitFor(()=>expect(field).toHaveValue(""));
 expect(await screen.findByText("That key was not accepted.")).toBeInTheDocument();
});
it.each([true, false])("guards a pending confirm failure when setup is closed: %s", async closed => {
  const fresh = {...apiReady,default:null,api_key:{enabled:false,provider:null,key_present:false,key_last4:null},consent_current:false};
  const pending = deferred();
  cloudInvoke.mockImplementation(async command => {
    if (command === "cloud_status") return fresh;
    if (command === "api_key_disclosure") return {version:"current",strings:["Use Anthropic", "Question and passages go to Anthropic.", "Billing", "Removal", "I understand"]};
    if (command === "api_key_confirm") return pending.promise;
  });
  render(<App />);
  at("Settings");
  await userEvent.click(await screen.findByRole("button", {name:"Set up"}));
  await userEvent.click(await screen.findByRole("button", {name:"I understand"}));
  expect(cloudInvoke).toHaveBeenCalledWith("api_key_confirm", {provider:"anthropic",disclosureVersion:"current"});
  if (closed) {
    await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  }
  await act(async () => pending.reject(closed ? "cancelled" : "Consent failed"));
  const answers = screen.getByRole("region", {name:"Answers"});
  if (closed) {
    expect(within(answers).queryByRole("status")).not.toBeInTheDocument();
    expect(screen.queryByText("cancelled")).not.toBeInTheDocument();
  } else {
    expect(within(answers).getByRole("status")).toHaveTextContent("Consent failed");
  }
});

it("keeps Search and Index enabled during cloud Ask and ignores cancelled callbacks", async () => {
 cloudInvoke.mockResolvedValue(apiReady);const pending=deferred();let tokens:{onmessage:(t:string)=>void}|undefined;
 invoke.mockImplementation(async(command,args)=>{
  if(command==="pipeline_ask"){tokens=args.tokens;tokens!.onmessage("First token");return pending.promise;}
  if(command==="pipeline_search")return { hits: [{chunk:{chunk_id:"hit",doc_id:"doc",page:1,text:"Search hit"},score:1}], unavailable: [] };
  return {available:false};
 });
 render(<App />);
 await typeQuery();
 await at("Settings").findByText("Saved key ending in 1234",{exact:false});
 await userEvent.type(await pathField(),"/documents");await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));
 expect(await screen.findByText("First token")).toBeInTheDocument();expect(at("Search").getByRole("button",{name:"Search"})).toBeEnabled();expect(at("Raw").getByRole("button",{name:"Index folder"})).toBeEnabled();
 await userEvent.click(at("Search").getByRole("button",{name:"Search"}));expect(await screen.findByText("Search hit")).toBeInTheDocument();expect(screen.getByText("First token")).toBeInTheDocument();
 await userEvent.click(at("Raw").getByRole("button",{name:"Index folder"}));await waitFor(()=>expect(invoke).toHaveBeenCalledWith("pipeline_index",expect.anything()));
 expect(at("Search").getByText("First token")).toBeInTheDocument();
 await userEvent.click(at("Search").getByRole("button",{name:"Cancel answer"}));expect(modelsInvoke).toHaveBeenCalledWith("models_cancel",{kind:"cloud"});
 await act(async()=>{tokens!.onmessage("stale");pending.resolve({kind:"cancelled",answered_by:null});});expect(screen.queryByText(/First token|stale/)).not.toBeInTheDocument();
});
it("labels the chosen provider and replaces partial tokens on failure", async () => {
 cloudInvoke.mockResolvedValue(apiReady);
 invoke.mockImplementation(async(command,args)=>{if(command==="pipeline_ask"){args.tokens.onmessage("Partial answer");return {kind:"cloud_error",reason:"quota",message:"Account out of credit",answered_by:null};}return {available:false};});
 render(<App />);
 await typeQuery();
 await at("Settings").findByText("Saved key ending in 1234",{exact:false});await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));expect(await screen.findByText("Account out of credit")).toBeInTheDocument();expect(screen.queryByText("Partial answer")).not.toBeInTheDocument();
 invoke.mockImplementation(async(command)=>command==="pipeline_ask"?{kind:"answer",text:"Answer",citations:[],answered_by:"anthropic"}:{available:false});
 expect(screen.getByText("Answered by Anthropic")).toBeVisible();
 await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));expect(within(screen.getByRole("article")).getByText("Answered by Anthropic")).toBeVisible();
});

it("completes a local Ask and releases the pipeline after cloud Stop", async () => {
 const local = {...apiReady, default:"local"};
 cloudInvoke.mockImplementation(async command => command === "api_key_stop" ? {...local,api_key:{...local.api_key,enabled:false,key_present:false}} : local);
 modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:{sha256:"local"}}});
 const pending = deferred(); let tokens: {onmessage:(t:string)=>void} | undefined;
 invoke.mockImplementation(async (command,args) => {
  if(command === "pipeline_ask") {tokens=args.tokens;tokens!.onmessage("Local start");return pending.promise;}
  return {available:false};
 });
 render(<App />);
 await typeQuery();
 await at("Settings").findByText("Saved key ending in 1234",{exact:false});
 await userEvent.type(await pathField(),"/documents");
 expect(at("Search").getByText("Answered on this computer")).toBeVisible();
 await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));
 expect(await screen.findByText("Local start")).toBeInTheDocument();
 expect(at("Search").getByRole("button",{name:"Search"})).toBeDisabled();
 await userEvent.click(at("Settings").getByRole("button",{name:"Stop using Anthropic"}));
 expect(cloudInvoke).toHaveBeenCalledWith("api_key_stop",undefined);
 await act(async () => {tokens!.onmessage(" complete");pending.resolve({kind:"answer",text:"Local start complete",citations:[],answered_by:"local"});});
 expect(await at("Search").findByText("Local start complete")).toBeInTheDocument();
 expect(within(screen.getByRole("article")).getByText("Answered on this computer")).toBeVisible();
 for(const name of ["Index folder","Search","Ask"]) expect(controlView(name).getByRole("button",{name})).toBeEnabled();
});

it("drops a superseded paused status after resume and keeps polling the download", async () => {
  const paused = {...readyModels,answer:{state:"missing"},target:{pin:answerPin,state:"paused"},offer:[answerTier]};
  const downloading = {...paused,target:{pin:answerPin,state:"downloading"}};
  const slow = deferred();
  const adding = deferred();
  modelsInvoke.mockResolvedValue(paused);
  invoke.mockImplementation(command => command === "answer_add" ? adding.promise : Promise.resolve({available:false}));
  vi.useFakeTimers();
  try {
    await act(async () => { render(<App />); });
    expect(at("Models").getByText(/Download paused/)).toBeInTheDocument();
    modelsInvoke.mockReturnValueOnce(slow.promise);
    await act(async () => { modelEvents.callback?.(); });
    await act(async () => { at("Models").getByRole("button",{name:/^Add answer model · /}).click(); });
    expect(invoke).toHaveBeenCalledWith("answer_add",{tierIndex:0});
    modelsInvoke.mockResolvedValue(downloading);
    await act(async () => { modelEvents.callback?.(); });
    expect(screen.getByText(/Downloading answer model/)).toBeInTheDocument();
    await act(async () => { await vi.advanceTimersByTimeAsync(500); });
    await act(async () => { slow.resolve(paused); });
    expect(screen.getByText(/Downloading answer model/)).toBeInTheDocument();
    expect(screen.queryByText(/Download paused/)).not.toBeInTheDocument();
    const checks = () => modelsInvoke.mock.calls.filter(([command]) => command === "models_status").length;
    const before = checks();
    await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
    expect(checks()).toBe(before + 10);
    await act(async () => { adding.resolve(undefined); });
  } finally { vi.useRealTimers(); }
});


it.each(["wrong provider", "keyless", "saved current"])("A8 reuses only matching saved consent: %s", async state => {
  const status = {...apiReady, consent_provider:"openai", consent_version_current:true, consent_current:state === "saved current",
    api_key:{enabled:true,provider:state === "wrong provider" ? "anthropic" : "openai",key_present:state !== "keyless",key_last4:null}};
  cloudInvoke.mockImplementation(async command => command === "api_key_disclosure" ? {version:"current",strings:["Use your OpenAI API key"]} : status);
  render(<App />);
  await userEvent.click(await at("Settings").findByRole("button",{name:state === "saved current" ? "Replace key" : "Review and confirm"}));
  if (state === "saved current") expect(await screen.findByLabelText("API key")).toBeInTheDocument();
  else { expect(await screen.findByText("Use your OpenAI API key")).toBeInTheDocument(); expect(screen.queryByLabelText("API key")).not.toBeInTheDocument(); }
  expect(screen.queryByRole("button", {name:/Finish changing|Cancel change/})).not.toBeInTheDocument();
});

it("uses the saved OpenAI provider from the chooser", async () => {
  const status = {...apiReady,default:null,consent_current:false,api_key:{enabled:false,provider:"openai",key_present:false,key_last4:null}};
  cloudInvoke.mockImplementation(async (command,args) => command === "api_key_disclosure" ? {version:"current",strings:[`Use your ${args.provider === "openai" ? "OpenAI" : "Anthropic"} API key`]} : status);
  render(<App />); at("Search");
  const chooser = await screen.findByRole("complementary",{name:"How should vectorAIz write answers?"});
  await userEvent.click(within(chooser).getByRole("button",{name:"Set up"}));
  expect(await screen.findByText("Use your OpenAI API key")).toBeInTheDocument();
});

it("refreshes cloud status when models change", async () => {
  render(<App />);
  await waitFor(() => expect(cloudInvoke).toHaveBeenCalledWith("cloud_status",undefined));
  cloudInvoke.mockClear();
  await act(async () => {modelEvents.callback?.();});
  expect(cloudInvoke).toHaveBeenCalledWith("cloud_status",undefined);
});

it("offers answer models after turning off the smallest model from the smaller-model flow", async () => {
  const medium = {...answerTier,tier_index:1,pin:{...answerPin,name:"Medium model",sha256:"medium",size:5_000_000_000}};
  const large = {...answerTier,tier_index:2,pin:{...answerPin,name:"Large model",sha256:"large",size:20_000_000_000}};
  const initial = {...readyModels,answer:{state:"ready",pin:answerPin},offer:[answerTier,medium,large]};
  modelsInvoke.mockResolvedValue(initial);
  invoke.mockImplementation(async command => {
    if (command === "answer_turn_off") { modelsInvoke.mockResolvedValue({...initial,answer:{state:"none"}}); cloudInvoke.mockResolvedValue({...apiReady, default:null}); }
    return command === "pipeline_ask" ? {kind:"no_answer"} : {available:false};
  });
  render(<App />);
  await typeQuery();
  await userEvent.click(await at("Models").findByRole("button",{name:"Use a smaller model"}));
  expect(screen.queryByRole("button",{name:/^Switch to /})).not.toBeInTheDocument();
  await userEvent.click(at("Models").getByRole("button",{name:"Turn off"}));
  await waitFor(() => expect(screen.queryByRole("button",{name:"Turn off"})).not.toBeInTheDocument());
  await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));
  expect(await screen.findByRole("complementary",{name:"How should vectorAIz write answers?"})).toBeInTheDocument();
  expect(await at("Models").findAllByRole("button",{name:/^Add answer model · /})).toHaveLength(3);
});

it("keeps the offered tier rows in place through download, checking and completion", async () => {
  cloudInvoke.mockResolvedValue({...apiReady, default:null, api_key:{...apiReady.api_key,enabled:false,key_present:false}});
  const medium = {...answerTier,tier_index:1,pin:{...answerPin,name:"Medium model",sha256:"medium",size:5_000_000_000}};
  const large = {...answerTier,tier_index:2,pin:{...answerPin,name:"Large model",sha256:"large",size:20_000_000_000}};
  const initial = {...readyModels,answer:{state:"none"},offer:[answerTier,medium,large]};
  modelsInvoke.mockResolvedValue(initial);
  const pending = deferred();
  invoke.mockImplementation(async command => command === "pipeline_ask" ? {kind:"no_answer"} : command === "answer_add" ? pending.promise : {available:false});
  const {container} = render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button",{name:"Ask"})).toBeEnabled());
  await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));
  await at("Models").findAllByRole("button",{name:/^Add answer model · /});
  const rows = Array.from(container.querySelectorAll("[data-answer-tier]"));
  expect(rows.map(row => row.getAttribute("data-answer-tier"))).toEqual(["2","1","0"]);
  await userEvent.click(within(rows[2] as HTMLElement).getByRole("button"));
  for (const state of ["downloading","checking","startup-check"]) {
    modelsInvoke.mockResolvedValue({...initial,answer:{state:state === "downloading" ? "none" : "checking",pin:answerPin},target:state === "startup-check" ? undefined : {pin:answerPin,state}});
    await act(async () => {modelEvents.callback?.();});
    expect(Array.from(container.querySelectorAll("[data-answer-tier]"))).toEqual(rows);
    for (const row of rows) expect(within(row as HTMLElement).getByRole("button")).toBeDisabled();
  }
  modelsInvoke.mockResolvedValue({...initial,answer:{state:"ready",pin:answerPin}});
  await act(async () => {pending.resolve(undefined);});
  expect(Array.from(container.querySelectorAll("[data-answer-tier]"))).toEqual(rows);
  expect(within(rows[2] as HTMLElement).getByRole("button",{name:"In use"})).toBeDisabled();
  for (const row of rows.slice(0,2)) expect(within(row as HTMLElement).getByRole("button")).toBeEnabled();
});

it("renders safe answer Markdown and leaves citations unchanged", async () => {
  invoke.mockImplementation(async command => command === "pipeline_ask" ? {kind:"answer",text:'**bold** and *italic* [1]\n- item\n<script>alert(1)</script> [web](https://example.com)',citations:[{number:1,doc_id:"doc",page:2}],answered_by:"local"} : {available:false});
  const {container} = render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button",{name:"Ask"})).toBeEnabled());
  await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));
  expect(await screen.findByText("bold")).toHaveProperty("tagName","STRONG");
  expect(screen.getByText("italic")).toHaveProperty("tagName","EM");
  expect(screen.getByText("item")).toHaveProperty("tagName","LI");
  expect(screen.getByText('<script>alert(1)</script> [web](https://example.com)')).toBeInTheDocument();
  expect(container.querySelector("article script, article a")).toBeNull();
  expect(screen.getByText("[1] Document doc · Page 2")).toBeInTheDocument();
});


it("A8 requires disclosure for an upgraded keyless confirmation", async () => {
  const status = {...apiReady,default:null,consent_provider:"anthropic",consent_version_current:true,consent_current:false,
    api_key:{enabled:false,provider:null,key_present:false,key_last4:null}};
  cloudInvoke.mockImplementation(async command => command === "api_key_disclosure" ? {version:"current",strings:["Use your Anthropic API key"]} : status);
  render(<App />); at("Search");
  const chooser = await screen.findByRole("complementary",{name:"How should vectorAIz write answers?"});
  expect(screen.getAllByRole("button",{name:"Set up"})).toHaveLength(1);
  await userEvent.click(within(chooser).getByRole("button",{name:"Set up"}));
  expect(await screen.findByText("Use your Anthropic API key")).toBeInTheDocument();
  expect(screen.queryByLabelText("API key")).not.toBeInTheDocument();
  expect(cloudInvoke.mock.calls.some(([command]) => command === "api_key_confirm")).toBe(false);
});


const connectedApp = {client_id: "a".repeat(32), app: "other", name: "Research app", created_at: "2026-11-02", created_at_display:"OS connected", last_call_display:"OS last", last_call: "2026-11-02T12:00:00Z", revoked: false, consent_current: true};
const appStatus = (clients: (Omit<typeof connectedApp,"last_call"> & {last_call?: string | null})[] = [connectedApp]) => ({enabled: true, off: false, clients, recent: []});
it("requires the named app disclosure before exposing connection snippets", async () => {
  appInvoke.mockImplementation(async (command, args) => {
    if (command === "app_status") return appStatus([]);
    if (command === "app_disclosure") return {version: "current", strings: [`Connect ${args.name}`, "Research app will be able to search your vectorAIz library and read whole documents from it.", "What vectorAIz already sent can't be taken back.", "Connect Research app"]};
    if (command === "app_connect_other") return {client_id: connectedApp.client_id, bridge: "/Applications/vectorAIz.app/Contents/MacOS/vectoraiz-mcp", json: "JSON snippet", toml: "TOML snippet", command: "bridge --client id"};
  });
  render(<App />);
  await userEvent.click(at("Connect to My AI").getByRole("button", {name: "Connect another app"}));
  await userEvent.type(screen.getByLabelText("App name"), "Research app");
  await userEvent.click(screen.getByRole("button", {name: "Continue"}));
  expect(await screen.findByText("Your whole library")).toBeInTheDocument();
  expect(appInvoke.mock.calls.filter(([c]) => c === "app_connect_other")).toHaveLength(0);
  await userEvent.click(within(screen.getByRole("dialog")).getByRole("button", {name: "Connect Research app"}));
  expect(await screen.findByText("TOML snippet")).toBeInTheDocument();
  expect(appInvoke).toHaveBeenCalledWith("app_connect_other", {name: "Research app", disclosureVersion: "current"});
  expect(cloudInvoke.mock.calls.filter(([c]) => c === "answer_path_set")).toHaveLength(0);
});
it("reconfirms the same AI app id without creating a replacement", async () => {
  appInvoke.mockImplementation(async command => {
    if (command === "app_status") return appStatus([{...connectedApp, consent_current: false}]);
    if (command === "app_disclosure") return {version: "new", strings: ["Connect Research app", "Disclosure", "Removal boundary", "Connect Research app"]};
  });
  render(<App />);
  await userEvent.click(await at("Connect to My AI").findByRole("button", {name: "Review and confirm"}));
  await userEvent.click(await within(screen.getByRole("dialog")).findByRole("button", {name: "Connect Research app"}));
  await waitFor(() => expect(appInvoke).toHaveBeenCalledWith("app_confirm", {clientId: connectedApp.client_id, disclosureVersion: "new"}));
  expect(appInvoke.mock.calls.some(([c]) => c === "app_connect_other")).toBe(false);
});
it("shows the handoff boundary after removal and retains the working Ask path", async () => {
  let removed = false;
  appInvoke.mockImplementation(async command => {
    if (command === "app_status") return appStatus(removed ? [] : [connectedApp]);
    if (command === "app_disconnect") {removed = true; return {message: "Research app can no longer read your library. A result vectorAIz already sent may still arrive in Research app, and what it already has can't be taken back."};}
  });
  render(<App />);
  await typeQuery();
  expect(await screen.findByText("Connected to Research app. Ask in Research app, and it searches your library here.")).toBeInTheDocument();
  expect(at("Search").getByRole("button", {name: "Ask"})).toBeEnabled();
  await userEvent.click(at("Connect to My AI").getByRole("button", {name: "Remove Research app"}));
  expect(await screen.findByText(/A result vectorAIz already sent may still arrive/)).toBeInTheDocument();
  expect(at("Search").getByRole("button", {name: "Ask"})).toBeEnabled();
});
it("shows channel and failed-save notices, activity and Retry", async () => {
  appInvoke.mockImplementation(async command => command === "app_status" ? {...appStatus(), channel_error: "vectorAIz can't open its local channel. Restart your computer, then try again.", save_failed: "Research app can't read your library until vectorAIz restarts.", recent: [{time: "now", client: "Research app", tool: "search", allowed: false, refusal_code: "access_denied", result_count: 0}]} : {});
  render(<App />);
  expect(await screen.findByText(/can't open its local channel/)).toBeInTheDocument();
  expect(screen.getByText("Research app can't read your library until vectorAIz restarts.")).toBeInTheDocument();
  expect(at("Connect to My AI").getByText("Refused")).toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", {name: "Retry"}));
  expect(appInvoke).toHaveBeenCalledWith("app_access_retry", undefined);
  expect(at("Diagnostics").getByText("AI apps connect through a local channel on this computer. vectorAIz opens no network port for them.")).toBeInTheDocument();
});
it("keeps Search retryable after an MCP-held inference lock reports busy", async () => {
  let attempts = 0;
  invoke.mockImplementation(async command => {
    if (command === "pipeline_search") {if (++attempts === 1) throw "vectorAIz is busy indexing. Try again in a moment."; return { hits: [{chunk: {chunk_id: "c", doc_id: "d", page: 1, text: "Available after MCP"}, score: 1}], unavailable: [] };}
    return {};
  });
  render(<App />);
  await typeQuery();
  await userEvent.click(at("Search").getByRole("button", {name: "Search"}));
  expect(await screen.findByRole("alert")).toHaveTextContent("vectorAIz is busy indexing. Try again in a moment.");
  await userEvent.click(at("Search").getByRole("button", {name: "Search"}));
  expect(await screen.findByText("Available after MCP")).toBeInTheDocument();
});

it("shows the connected-app line and in-app chooser when no in-app answer path is configured", async () => {
  appInvoke.mockResolvedValue(appStatus());
  cloudInvoke.mockResolvedValue({default: null, api_key: {enabled: false, provider: null, key_present: false}, consent_current: false});
  render(<App />);
  await typeQuery();
  expect(await screen.findByText("Connected to Research app. Ask in Research app, and it searches your library here.")).toBeInTheDocument();
  expect(at("Search").getByRole("button", {name: "Search"})).toBeEnabled();
  expect(screen.getByRole("button", {name: "Ask"})).toBeEnabled();
  expect(screen.getByRole("heading", {name:"Claude Desktop", level:3})).toBeInTheDocument();
  const chooser = screen.getByRole("complementary", {name: "How should vectorAIz write answers?"});
  expect(within(chooser).getAllByRole("heading", {level: 3}).map(h => h.textContent)).toEqual(["On this computer.", "With your API key.", "Claude Desktop"]);
  expect(cloudInvoke.mock.calls.some(([c]) => c === "answer_path_set")).toBe(false);
});

it("gives generic clients the no-call connection message", async () => {
  appInvoke.mockImplementation(async command => command === "app_status" ? appStatus() : {connected: false, reason: "no_call"});
  render(<App />);
  await userEvent.click(await at("Connect to My AI").findByRole("button", {name: "Test the connection"}));
  expect(await screen.findByText("No request from this app yet. Ask it to search your vectorAIz library during the test.")).toBeInTheDocument();
  expect(screen.queryByText(/The Claude Desktop entry/)).not.toBeInTheDocument();
});


it.each([false, true])("A8 keyless profiles use Review and confirm (enabled=%s)", async enabled => {
  cloudInvoke.mockResolvedValue({...apiReady, consent_current:false, api_key:{...apiReady.api_key, enabled, key_present:false, key_last4:null}});
  render(<App />);
  expect(await at("Settings").findByRole("button",{name:"Review and confirm"})).toBeEnabled();
});

it.each([true, false])("announces a saved-key answer switch only when committed (switched=%s)", async switched => {
  let saved = false;
  cloudInvoke.mockImplementation(async command => {
    if (command === "api_key_disclosure") return {version:"current", strings:[]};
    if (command === "api_key_set") {saved = true; return {...apiReady, answers_switched:switched};}
    return {...apiReady, default:saved || !switched ? "api_key" : "local"};
  });
  modelsInvoke.mockResolvedValue({...readyModels, answer:{state:"ready",pin:answerPin}});
  render(<App />);
  await userEvent.click(await at("Settings").findByRole("button",{name:"Replace key"}));
  await userEvent.type(await screen.findByLabelText("API key"),"sk-test-5678");
  await userEvent.click(screen.getByRole("button",{name:"Check and save key"}));
  expect(await screen.findByText(/Your key is stored/)).toHaveTextContent(switched ? "Answers now use Anthropic." : "Your key is stored in this computer's password store.");
  expect(at("Settings").getByLabelText("Answer path")).toHaveValue("api_key");
  if (!switched) expect(screen.queryByText(/Answers now use/)).not.toBeInTheDocument();
});

it("hides unfinished emphasis during Ask and restores a finished unmatched marker", async () => {
  const pending = deferred();
  let tokens: {onmessage:(text:string)=>void} | undefined;
  invoke.mockImplementation(async (command, args) => {
    if (command === "pipeline_ask") {tokens = args.tokens; tokens!.onmessage("**Key fa"); return pending.promise;}
    return {available:false};
  });
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(at("Search").getByRole("button",{name:"Ask"})).toBeEnabled());
  await userEvent.click(at("Search").getByRole("button",{name:"Ask"}));
  expect(await screen.findByText("Key fa")).toBeInTheDocument();
  expect(screen.queryByText("**Key fa")).not.toBeInTheDocument();
  await act(async () => pending.resolve({kind:"answer",text:"price*",citations:[],answered_by:"local"}));
  expect(await screen.findByText("price*")).toBeInTheDocument();
});

it.each(["missing", "failed"])("allows reacquiring the pinned answer model when %s", async state => {
  modelsInvoke.mockResolvedValue({...readyModels, answer:{state,pin:answerPin},offer:[answerTier]});
  render(<App />);
  expect(await at("Models").findByRole("button",{name:/^Add answer model · /})).toBeEnabled();
  expect(screen.queryByRole("button",{name:/^Switch to /})).not.toBeInTheDocument();
});

it.each([
  "Your key is stored, but vectorAIz couldn't save credential cleanup progress. Cleanup will be retried.",
  "Your Anthropic key couldn't be removed from this computer's password store yet. vectorAIz will try again.",
])("announces a committed provider switch separately from cleanup: %s", async warning => {
  let saved = false;
  const committed = {...apiReady, api_key:{...apiReady.api_key,provider:"openai"}, answers_switched:true, cleanup_pending:true, message:warning};
  cloudInvoke.mockImplementation(async command => {
    if (command === "api_key_disclosure") return {version:"current", strings:["", "", "", "", "I understand"]};
    if (command === "api_key_set") {saved = true; return committed;}
    return saved ? committed : {...apiReady,default:"local"};
  });
  modelsInvoke.mockResolvedValue({...readyModels, answer:{state:"ready",pin:answerPin}});
  render(<App />);
  await userEvent.click(await at("Settings").findByRole("button",{name:"Change provider"}));
  await userEvent.click(await screen.findByRole("button",{name:"I understand"}));
  await userEvent.type(await screen.findByLabelText("API key"),"sk-test-5678");
  await userEvent.click(screen.getByRole("button",{name:"Check and save key"}));
  expect(await screen.findByText("Your key is stored in this computer's password store. Answers now use OpenAI.")).toBeInTheDocument();
  expect(screen.getByText(warning)).toBeInTheDocument();
  expect(at("Settings").getByLabelText("Answer path")).toHaveValue("api_key");
});

it("A3.3.1 keeps exactly one Claude connect button with chooser and open disclosure", async () => {
  cloudInvoke.mockResolvedValue({default:null,api_key:{enabled:false},consent_current:false});
  appInvoke.mockImplementation(async command => command === "app_disclosure" ? {version:"current", strings:["Connect Claude Desktop","Disclosure","Removal","Connect Claude Desktop"], extension:"Extension disclosure"} : appStatus([]));
  render(<App />); at("Search");
  await screen.findByRole("complementary",{name:"How should vectorAIz write answers?"});
  expect(screen.getAllByRole("button",{name:"Connect Claude Desktop"})).toHaveLength(1);
  await userEvent.click(screen.getByRole("button",{name:"Connect Claude Desktop"}));
  expect(await screen.findByText("Extension disclosure")).toBeInTheDocument();
  expect(screen.getAllByRole("button",{name:"Connect Claude Desktop"})).toHaveLength(1);
  expect(within(screen.getByRole("dialog")).getByRole("button",{name:"Connect Claude Desktop"})).toBeInTheDocument();
});
it("A4.4 Done clears the connection dialog and every snippet", async () => {
  let connected=false;
  appInvoke.mockImplementation(async command => {
    if(command === "app_status") return appStatus(connected ? [connectedApp] : []);
    if(command === "app_disclosure") return {version:"current",strings:["Connect Research app","Disclosure","Removal","Connect Research app"]};
    if(command === "app_connect_other") { connected=true; return {client_id:connectedApp.client_id,bridge:"private bridge",json:"private JSON",toml:"private TOML",command:"private command"}; }
    if(command === "app_disconnect") {connected=false; return {message:"Removed"};}
  });
  render(<App />);
  await userEvent.click(at("Connect to My AI").getByRole("button",{name:"Connect another app"}));
  await userEvent.type(screen.getByLabelText("App name"),"Research app");
  await userEvent.click(screen.getByRole("button",{name:"Continue"}));
  await userEvent.click(await screen.findByRole("button",{name:"Connect Research app"}));
  await screen.findByText("private JSON");
  await userEvent.click(screen.getByRole("button",{name:"Done"}));
  expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  expect(screen.queryByText(/private/)).not.toBeInTheDocument();
  expect(screen.queryByRole("button",{name:"Cancel"})).not.toBeInTheDocument();
});
it("A4.5 renders OS display strings unchanged", async () => {
  appInvoke.mockResolvedValue({...appStatus([{...connectedApp,created_at_display:"OS connected",last_call_display:"OS last"}]),recent:[{time:"2026-11-04T11:32:45.123456Z",time_display:"OS activity",client:"Research app",tool:"search",allowed:true,result_count:2}]});
  render(<App />);
  expect(await at("Connect to My AI").findByText("Connected OS connected")).toBeInTheDocument();
  expect(screen.getByText("Last request OS last")).toBeInTheDocument();
  expect(screen.getByRole("row", {name:"OS activity Research app search Allowed 2"})).toBeInTheDocument();
  expect(screen.queryByText(/123456Z/)).not.toBeInTheDocument();
});
it("A3.3.4 uses set up until an allowed request and keeps Test waiting for a fresh event", async () => {
  const pending=deferred();
  const claude={...connectedApp,app:"claude_desktop",name:"Claude Desktop",last_call:null};
  appInvoke.mockImplementation(async command => command === "app_status" ? appStatus([claude]) : pending.promise);
  render(<App />); at("Search");
  expect(await screen.findByText("Finish setting up vectorAIz in Claude Desktop, then ask it to search your vectorAIz library.")).toBeInTheDocument();
  expect(within(screen.getByRole("region", {name:"Search"})).queryByText(/^Connected to/)).not.toBeInTheDocument();
  await userEvent.click(at("Connect to My AI").getByRole("button",{name:"Test the connection"}));
  expect(screen.getByText("Waiting for Claude Desktop. In a new chat in Claude Desktop, ask it to search your vectorAIz library.")).toBeInTheDocument();
  await act(async () => pending.resolve({connected:false}));
  expect(await screen.findByText(/^No request from Claude Desktop yet/)).toBeInTheDocument();
});
it("A3.3.5 refreshes delayed completion counts and tool errors on activity events", async () => {
  let count=0; let error:string|undefined;
  appInvoke.mockImplementation(async () => ({...appStatus(),recent:[{time:"2026-11-04T12:00:00Z",client:"Research app",tool:"search",allowed:true,result_count:count,refusal_code:error}]}));
  render(<App />);
  await at("Connect to My AI").findByRole("row", {name:"Research app search Allowed 0"});
  await act(async () => {count=3; appEvents.callback?.();});
  expect(await screen.findByRole("row", {name:"Research app search Allowed 3"})).toBeInTheDocument();
  await act(async () => {error="tool_error"; appEvents.callback?.();});
  expect(await screen.findByRole("row", {name:"Research app search Allowed · tool_error 3"})).toBeInTheDocument();
});
it("A3.3.6 opens the API key panel inside Answers with your API key", async () => {
  cloudInvoke.mockImplementation(async command => command === "api_key_disclosure" ? {version:"current",strings:["Use your Anthropic API key","Disclosure","Billing","Removal","Use Anthropic"]} : {default:"local",api_key:{enabled:false}});
  render(<App />);
  await userEvent.click(await at("Settings").findByRole("button",{name:"Set up"}));
  const panel=await screen.findByRole("dialog",{name:"Use your Anthropic or OpenAI API key"});
  expect(within(screen.getByRole("complementary",{name:"Answers with your API key"})).getByRole("dialog")).toBe(panel);
});
it("A3.3.7 keeps the active model outside offered tiers and offers download for missing models", async () => {
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:{...answerPin,name:"Unlisted active model",sha256:"active",size:8_000_000_000}},offer:[answerTier]});
  render(<App />);
  const inUse=await at("Models").findByRole("button",{name:"In use"});
  expect(inUse).toBeDisabled();
  expect(inUse.parentElement).toHaveTextContent("Unlisted active model");
  await userEvent.click(at("Models").getByRole("button",{name:"Use a smaller model"}));
  expect(await at("Models").findByRole("button",{name:/^Add answer model · /})).toBeEnabled();
  expect(screen.queryByRole("button",{name:/^Switch to /})).not.toBeInTheDocument();
});
it.each(["ready", "checking", "missing", "failed"])("shows In use for an unlisted pin only when ready (%s)", async state => {
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state,pin:{...answerPin,name:"Unlisted active model",sha256:"active"}},offer:[answerTier]});
  render(<App />);
  await at("Models").findByRole("button",{name:"Use a smaller model"});
  if (state === "ready") {
    expect(at("Models").getByRole("button",{name:"In use"})).toBeDisabled();
  } else {
    expect(screen.queryByRole("button",{name:"In use"})).not.toBeInTheDocument();
  }
});
it.each(["/data/ai-apps/vectoraiz-claude.mcpb", "C:\\Users\\Test User\\ai-apps\\vectoraiz-claude.mcpb"])("keeps extension fallback after an unsuccessful OS open and reveals only the generated file (%s)", async bundle => {
  appInvoke.mockImplementation(async command => {
    if(command === "app_status") return appStatus([]);
    if(command === "app_disclosure") return {version:"current",strings:["Connect Claude Desktop","Disclosure","Removal","Connect Claude Desktop"]};
    if(command === "app_connect_claude") return {client_id:"a".repeat(32),bundle,moved:true,opened:"reveal"};
  });
  render(<App />);
  await userEvent.click(at("Connect to My AI").getByRole("button",{name:"Connect Claude Desktop"}));
  await userEvent.click(await within(screen.getByRole("dialog")).findByRole("button",{name:"Connect Claude Desktop"}));
  expect(await screen.findByText(/^Drag this file onto Claude Desktop/)).toBeInTheDocument();
  expect(screen.getByText(bundle)).toBeInTheDocument();
  expect(screen.getByText("vectorAIz has moved. In Claude Desktop, uninstall vectorAIz under Settings → Desktop app → Extensions, then install this file.")).toBeInTheDocument();
  await userEvent.click(screen.getByRole("button",{name:"Show the file"}));
  expect(appInvoke).toHaveBeenCalledWith("app_show_extension",undefined);
});

it.each(["claude_desktop", "other"])("A5.3 hides chooser Connect throughout the %s dialog and restores it after Cancel and Done", async kind => {
  cloudInvoke.mockResolvedValue({default:null,api_key:{enabled:false},consent_current:false});
  appInvoke.mockImplementation(async command => {
    if (command === "app_disclosure") return {version:"current", strings:["Connect", "Disclosure", "Removal", "Grant access"]};
    if (command === "app_connect_claude") return {client_id:connectedApp.client_id,bundle:"bundle.mcpb",opened:"reveal"};
    if (command === "app_connect_other") return {client_id:connectedApp.client_id,bridge:"bridge",json:"JSON snippet",toml:"TOML snippet",command:"command"};
    return appStatus([]);
  });
  render(<App />); at("Search");
  await screen.findByRole("complementary", {name:"How should vectorAIz write answers?"});
  const opener = kind === "claude_desktop" ? "Connect Claude Desktop" : "Connect another app";
  const expectOpeners = (visible: boolean) => {
    for (const name of ["Connect Claude Desktop", "Connect another app"]) {
      if (visible) expect(at(name === "Connect Claude Desktop" ? "Search" : "Connect to My AI").getByRole("button", {name})).toBeInTheDocument();
      else expect(screen.queryByRole("button", {name})).not.toBeInTheDocument();
    }
    if (visible) expect(within(at("Search").getByRole("complementary", {name:"How should vectorAIz write answers?"})).getByRole("button", {name:"Connect Claude Desktop"})).toBeInTheDocument();
  };
  await userEvent.click(at(kind === "claude_desktop" ? "Search" : "Connect to My AI").getByRole("button", {name:opener}));
  await screen.findByRole("dialog");
  expectOpeners(false);
  await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
  expectOpeners(true);
  await userEvent.click(at(kind === "claude_desktop" ? "Search" : "Connect to My AI").getByRole("button", {name:opener}));
  if (kind === "other") {
    await userEvent.type(screen.getByLabelText("App name"), "Research app");
    await userEvent.click(screen.getByRole("button", {name:"Continue"}));
  }
  await userEvent.click(await screen.findByRole("button", {name:"Grant access"}));
  await screen.findByRole("button", {name:"Done"});
  expectOpeners(false);
  await userEvent.click(screen.getByRole("button", {name:"Done"}));
  expectOpeners(true);
});

it.each(["Claude Desktop", "Research app"])("A5.2 replaces setup guidance for %s on the first call", async name => {
  let called = false;
  appInvoke.mockImplementation(async () => appStatus([{...connectedApp, name, last_call:called ? "2026-11-05T12:00:00Z" : null}]));
  render(<App />);
  const guidance = `Finish setting up vectorAIz in ${name}, then ask it to search your vectorAIz library.`;
  expect(await screen.findByText(guidance)).toBeInTheDocument();
  await act(async () => { called = true; appEvents.callback?.(); });
  expect(await screen.findByText(`Connected to ${name}. Ask in ${name}, and it searches your library here.`)).toBeInTheDocument();
  expect(screen.queryByText(guidance)).not.toBeInTheDocument();
});

it("A6.1 gives the cloud API key the existing text-box classes", async () => {
  cloudInvoke.mockImplementation(async command => command === "api_key_disclosure" ? {version:"current",strings:["Use your Anthropic API key","Disclosure","Billing","Removal","Use Anthropic"]} : {default:"local",api_key:{enabled:false}});
  render(<App />);
  await userEvent.click(await at("Settings").findByRole("button", {name:"Set up"}));
  await userEvent.click(await screen.findByRole("button", {name:"Use Anthropic"}));
  expect(await screen.findByLabelText("API key")).toHaveClass("bg-white text-slate-950 p-2 w-full");
});

it.each([true, false])("A6.2 hides chooser Connect for a Claude client (current=%s), preserves its id on confirmation and restores Connect after Remove", async current => {
  const claude = {...connectedApp,app:"claude_desktop",name:"Claude Desktop",consent_current:current};
  let clients = [claude];
  cloudInvoke.mockResolvedValue({default:null,api_key:{enabled:false},consent_current:false});
  appInvoke.mockImplementation(async (command, args) => {
    if (command === "app_status") return appStatus(clients);
    if (command === "app_disclosure") return {version:"new",strings:["Connect", "Disclosure", "Removal", "Grant access"]};
    if (command === "app_confirm") {clients = clients.map(c => c.client_id === args.clientId ? {...c,consent_current:true} : c); return {};}
    if (command === "app_disconnect") {clients = clients.filter(c => c.client_id !== args.clientId); return {message:"Removed"};}
  });
  render(<App />); at("Search");
  const chooser = await screen.findByRole("complementary", {name:"How should vectorAIz write answers?"});
  await at("Connect to My AI").findByRole("button", {name:"Remove Claude Desktop"});
  expect(within(chooser).queryByRole("button", {name:"Connect Claude Desktop"})).not.toBeInTheDocument();
  if (!current) {
    await userEvent.click(at("Connect to My AI").getByRole("button", {name:"Review and confirm"}));
    expect(screen.queryByRole("button", {name:"Review and confirm"})).not.toBeInTheDocument();
    await userEvent.click(await screen.findByRole("button", {name:"Grant access"}));
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    expect(appInvoke).toHaveBeenCalledWith("app_confirm", {clientId:claude.client_id,disclosureVersion:"new"});
    expect(clients).toEqual([{...claude,consent_current:true}]);
    expect(appInvoke.mock.calls.some(([command]) => command === "app_connect_claude")).toBe(false);
    expect(screen.queryByRole("button", {name:"Review and confirm"})).not.toBeInTheDocument();
    expect(within(chooser).queryByRole("button", {name:"Connect Claude Desktop"})).not.toBeInTheDocument();
  }
  await userEvent.click(at("Connect to My AI").getByRole("button", {name:"Remove Claude Desktop"}));
  expect(await within(at("Search").getByRole("complementary", {name:"How should vectorAIz write answers?"})).findByRole("button", {name:"Connect Claude Desktop"})).toBeInTheDocument();
});

it.each(["revoked Claude", "other app"])("A6.2 shows chooser Connect with only a %s client", async kind => {
  const client = kind === "revoked Claude" ? {...connectedApp,app:"claude_desktop",name:"Claude Desktop",revoked:true} : connectedApp;
  cloudInvoke.mockResolvedValue({default:null,api_key:{enabled:false},consent_current:false});
  appInvoke.mockResolvedValue(appStatus([client]));
  render(<App />); at("Search");
  const chooser = await screen.findByRole("complementary", {name:"How should vectorAIz write answers?"});
  await waitFor(() => expect(appInvoke).toHaveBeenCalledWith("app_status", undefined));
  expect(within(chooser).getByRole("button", {name:"Connect Claude Desktop"})).toBeInTheDocument();
});

it("A7 opens on Prepare Data and reaches all six views by Tab and Enter with aria-current", async () => {
  render(<App />);
  expect(screen.getByRole("heading", {name:"Prepare Data"})).toBeVisible();
  const user = userEvent.setup();
  for (const name of ["Prepare Data", "Manage Data", "Published Data", "Search", "Connect to My AI", "Settings"]) {
    await user.tab();
    const link = screen.getByRole("link", {name});
    expect(link).toHaveFocus();
    await user.keyboard("{Enter}");
    expect(link).toHaveAttribute("aria-current", "page");
    expect(screen.getAllByRole("link").filter(item => item.hasAttribute("aria-current"))).toEqual([link]);
  }
});

it("A7 keeps the update banner on every view and manual results in Settings > General & About", async () => {
  invoke.mockResolvedValue(available);
  render(<App />);
  await screen.findByText("vectorAIz 0.0.3 is available");
  for (const name of ["Manage Data", "Connect to My AI", "Settings", "Search"]) {
    await userEvent.click(screen.getByRole("link", {name}));
    expect(screen.getByRole("button", {name:"Install and restart"})).toBeVisible();
    expect(screen.getByRole("button", {name:"Later"})).toBeVisible();
  }
  await userEvent.click(screen.getByRole("link", {name:"Settings"}));
  invoke.mockResolvedValue({available:false});
  await userEvent.click(screen.getByRole("tab", {name:"General & About"}));
  await userEvent.click(screen.getByRole("button", {name:"Check for updates"}));
  const updates = screen.getByRole("region", {name:"Updates"});
  expect(await within(updates).findByText("vectorAIz is up to date.")).toBeVisible();
  await userEvent.click(screen.getByRole("tab", {name:"General & About"}));
  const diagnostics = screen.getByText("Network activity and diagnostics").closest("details")!;
  expect(diagnostics.open).toBe(false);
  expect(within(diagnostics).getByText("Update checks: github.com (aidotmarket release downloads)")).toBeInTheDocument();
});

it.each(["download", "cancel", "error"])("A7 fresh profile downloads from Search, focuses Cancel, and keeps %s feedback in Models", async outcome => {
  const pending = deferred();
  modelsInvoke.mockImplementation(async (command, args) => {
    if (command === "models_status") return missingModels;
    if (command === "models_cancel") {pending.resolve(undefined); return;}
    if (command === "models_download") {
      args.progress.onmessage({file:"test.gguf",downloaded:20,total:100,attempt:1});
      await pending.promise;
      if (outcome !== "download") throw outcome === "cancel" ? "Model acquisition cancelled" : "Download failed";
      modelsInvoke.mockResolvedValue(readyModels);
    }
  });
  render(<App />); at("Search");
  await userEvent.click(await screen.findByRole("button", {name:/Download search model/}));
  expect(screen.getByRole("link", {name:"Settings"})).toHaveAttribute("aria-current", "page");
  expect(screen.getByRole("button", {name:"Cancel"})).toHaveFocus();
  const models = screen.getByRole("region", {name:"Models"});
  expect(within(models).getByText(/20 \/ 100 bytes/)).toBeVisible();
  if (outcome === "cancel") await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
  else await act(async () => pending.resolve(undefined));
  expect(await within(models).findByText(outcome === "download" ? "Models downloaded and verified." : outcome === "cancel" ? "Model acquisition cancelled" : "Download failed")).toBeVisible();
  if (outcome !== "download") expect(within(models).getByRole("button", {name:"Retry"})).toBeVisible();
});

it("A7 import from Search focuses Model folder and keeps import results in Settings > Install Models", async () => {
  modelsInvoke.mockImplementation(async command => command === "models_status" ? missingModels : [{file:"test.gguf",result:"sha256 mismatch"}]);
  render(<App />); at("Search");
  await userEvent.click(await screen.findByRole("button", {name:"Import from a folder"}));
  expect(screen.getByLabelText("Model folder")).toHaveFocus();
  await userEvent.type(screen.getByLabelText("Model folder"), "/models");
  await userEvent.click(screen.getByRole("button", {name:"Import models"}));
  expect(await within(screen.getByRole("region", {name:"Models"})).findByText("test.gguf: sha256 mismatch")).toBeVisible();
});

it.each(["success", "error", "cancel"])("A7 Add answer model from Search reveals and focuses offers; acquisition %s stays in Models", async outcome => {
  const pending = deferred();
  const status = {...readyModels,answer:{state:"none"},offer:[answerTier]};
  modelsInvoke.mockImplementation(async command => {
    if (command === "models_cancel") {pending.resolve(undefined); return;}
    return status;
  });
  cloudInvoke.mockResolvedValue({...apiReady,default:null,api_key:{enabled:false}});
  invoke.mockImplementation(async command => {
    if (command === "answer_add") {await pending.promise; if (outcome !== "success") throw outcome === "cancel" ? "Model acquisition cancelled" : "Download failed";}
    return {available:false};
  });
  render(<App />); at("Search");
  await userEvent.click(await screen.findByRole("button", {name:"Add answer model"}));
  const add = await screen.findByRole("button", {name:/^Add answer model · /});
  expect(add).toHaveFocus();
  expect(add.closest("section")).toHaveAccessibleName("Models");
  await userEvent.click(add);
  if (outcome === "cancel") await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
  else await act(async () => pending.resolve(undefined));
  if (outcome !== "success") expect(await within(screen.getByRole("region", {name:"Models"})).findByText(outcome === "cancel" ? "Model acquisition cancelled" : "Download failed")).toBeVisible();
  expect(screen.getByRole("link", {name:"Settings"})).toHaveAttribute("aria-current", "page");
});

it.each(["local", "api_key"])("A7 inline %s choice on Search focuses the surviving Question or search input", async path => {
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:answerPin}});
  cloudInvoke.mockImplementation(async (command, args) => command === "answer_path_set" ? {...apiReady,default:args.path} : {...apiReady,default:null});
  render(<App />); at("Search");
  await userEvent.click(await screen.findByRole("button", {name:path === "local" ? "Use on this computer" : "Use your API key"}));
  expect(screen.getByLabelText("Question or search")).toHaveFocus();
  expect(screen.queryByRole("complementary", {name:"How should vectorAIz write answers?"})).not.toBeInTheDocument();
});

it.each(["success", "cancel", "disclosure error", "confirm error", "save error"])("A7 API setup from Search keeps %s in Answers and follows focus targets", async outcome => {
  let saved = false;
  const fresh = {...apiReady,default:null,api_key:{enabled:false,provider:null,key_present:false,key_last4:null},consent_current:false};
  cloudInvoke.mockImplementation(async command => {
    if (command === "cloud_status") return saved ? apiReady : fresh;
    if (command === "api_key_disclosure") {if (outcome === "disclosure error") throw "Disclosure unavailable"; return {version:"current",strings:["Use Anthropic", "Question and passages go to Anthropic.", "Billing", "Removal", "I understand"]};}
    if (command === "api_key_confirm") {if (outcome === "confirm error") throw "Consent failed"; return fresh;}
    if (command === "api_key_set") {if (outcome === "save error") throw "Key rejected"; saved = true; return apiReady;}
  });
  render(<App />); at("Search");
  await userEvent.click(await screen.findByRole("button", {name:"Set up"}));
  const answers = screen.getByRole("region", {name:"Answers"});
  expect(within(answers).getByRole("dialog")).toBeVisible();
  expect(screen.getByLabelText("Provider")).toHaveFocus();
  if (outcome === "cancel" || outcome === "disclosure error") {
    if (outcome === "disclosure error") expect(await within(answers).findByText("Disclosure unavailable")).toBeVisible();
    await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
    expect(screen.getByRole("link", {name:"Search"})).toHaveAttribute("aria-current", "page");
    expect(screen.getByRole("button", {name:"Set up"})).toHaveFocus();
    return;
  }
  await userEvent.click(await screen.findByRole("button", {name:"I understand"}));
  if (outcome === "confirm error") {
    expect(await within(answers).findByText("Consent failed")).toBeVisible();
    return;
  }
  expect(screen.getByLabelText("API key")).toHaveFocus();
  await userEvent.type(screen.getByLabelText("API key"), "sk-fixture");
  await userEvent.click(screen.getByRole("button", {name:"Check and save key"}));
  if (outcome === "save error") {
    expect(await within(answers).findByText("Key rejected")).toBeVisible();
    expect(screen.getByLabelText("API key")).toHaveValue("");
  } else {
    expect(await within(answers).findByText(/Saved key ending in 1234/)).toHaveFocus();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  }
});

it.each(["success", "cancel", "error"])("A7 Claude from Search follows disclosure, card install and %s focus", async outcome => {
  let clients: typeof connectedApp[] = [];
  const claude = {...connectedApp,app:"claude_desktop",name:"Claude Desktop",last_call:""};
  const moveMessage = "Move vectorAIz to your Applications folder and reopen it before connecting AI apps.";
  cloudInvoke.mockResolvedValue({...apiReady,default:null,api_key:{enabled:false}});
  appInvoke.mockImplementation(async command => {
    if (command === "app_status") return appStatus(clients);
    if (command === "app_disclosure") return {version:"current",strings:["Connect Claude Desktop", "Anthropic handles what Claude reads.", "Whole documents", "Grant access"]};
    if (command === "app_connect_claude") {
      if (outcome === "error") throw moveMessage;
      clients = [claude];
      return {client_id:claude.client_id,bundle:"vectoraiz.mcpb",opened:"reveal"};
    }
  });
  render(<App />); at("Search");
  await userEvent.click(await screen.findByRole("button", {name:"Connect Claude Desktop"}));
  expect(await screen.findByRole("button", {name:"Grant access"})).toHaveFocus();
  if (outcome === "cancel") {
    await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
    expect(screen.getByRole("link", {name:"Search"})).toHaveAttribute("aria-current", "page");
    expect(screen.getByRole("button", {name:"Connect Claude Desktop"})).toHaveFocus();
    return;
  }
  await userEvent.click(screen.getByRole("button", {name:"Grant access"}));
  if (outcome === "error") {
    expect(await screen.findByText(moveMessage)).toBeVisible();
    await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
    expect(screen.getByRole("button", {name:"Connect Claude Desktop"})).toHaveFocus();
    return;
  }
  const card = await screen.findByRole("article", {name:"Claude Desktop"});
  expect(within(card).getByRole("button", {name:"Show the file"})).toHaveFocus();
  expect(within(card).getByText(/Finish setting up/)).toBeVisible();
  expect(within(card).getByRole("dialog")).toBeVisible();
  await userEvent.click(within(card).getByRole("button", {name:"Show the file"}));
  expect(appInvoke).toHaveBeenCalledWith("app_show_extension", undefined);
  await userEvent.click(within(card).getByRole("button", {name:"Done"}));
  expect(within(card).getByRole("button", {name:"Test the connection"})).toHaveFocus();
  expect(screen.getByRole("link", {name:"Connect to My AI"})).toHaveAttribute("aria-current", "page");
});

it.each(["local", "setup cancel", "setup error", "consent_required"])("A7 cloud recovery from Search: %s navigates and focuses its target", async outcome => {
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:answerPin}});
  invoke.mockImplementation(async command => command === "pipeline_ask" ? {kind:"cloud_error",reason:outcome === "consent_required" ? "consent_required" : "quota",message:"Cloud unavailable"} : {available:false});
  cloudInvoke.mockImplementation(async (command, args) => {
    if (command === "answer_path_set") return {...apiReady,default:args.path};
    if (command === "api_key_disclosure") {if (outcome === "setup error") throw "Disclosure failed"; return {version:"current",strings:["Title", "Transfer", "Billing", "Removal", "I understand"]};}
    return apiReady;
  });
  render(<App />);
  await typeQuery();
  await userEvent.click(await screen.findByRole("button", {name:"Ask"}));
  if (outcome === "local") {
    await userEvent.click(screen.getByRole("button", {name:"Use on this computer"}));
    expect(screen.getByLabelText("Question or search")).toHaveFocus();
    return;
  }
  if (outcome !== "consent_required") await userEvent.click(screen.getByRole("button", {name:"Use your Anthropic or OpenAI API key"}));
  expect(await screen.findByLabelText("Provider")).toHaveFocus();
  expect(screen.getByRole("region", {name:"Answers"})).toContainElement(screen.getByRole("dialog"));
  if (outcome === "setup error") expect(await screen.findByText("Disclosure failed")).toBeVisible();
  await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
  expect(screen.getByRole("button", {name:"Use your Anthropic or OpenAI API key"})).toHaveFocus();
});

it.each([[true,false], [false,true], [true,true], [false,false]])("A7 empty-library privacy (API enabled=%s, Claude connected=%s)", async (api, claude) => {
  cloudInvoke.mockResolvedValue({...apiReady,default:api ? "api_key" : null,api_key:{...apiReady.api_key,enabled:api,key_present:api}});
  appInvoke.mockResolvedValue(appStatus(claude ? [{...connectedApp,app:"claude_desktop",name:"Claude Desktop"}] : []));
  render(<App />); at("Search");
  await screen.findByRole("complementary", {name:"How should vectorAIz write answers?"}).catch(() => {});
  await waitFor(() => expect(appInvoke).toHaveBeenCalledWith("app_status",undefined));
  const footer = document.querySelector(".sidebar footer")!;
  expect(footer.textContent).toBe(`Version ${version}`);
  expect(!!screen.queryByText(/Everything stays on this computer/)).toBe(!api && !claude);
  expect(screen.queryByText("Your documents and questions stay on this computer.")).not.toBeInTheDocument();
  if (api) expect(screen.getByText("Answered by Anthropic")).toBeVisible();
  else expect(screen.queryByText("Answered on this computer")).not.toBeInTheDocument();
  at("Settings");
  // Transfer descriptions remain in the chooser whenever its original condition holds.
  if (!api) {
    expect(screen.getByText(/Your question and the matching passages go to the provider/)).toBeVisible();
    expect(screen.getByText(/Claude can read whole documents.*Anthropic handles/)).toBeVisible();
  }
});

it("A7 routes Ask Re-index to Manage Data and keeps indexing errors out of Ask", async () => {
  modelsInvoke.mockResolvedValue({...readyModels,needs_reindex:true,last_indexed_folder:"/docs"});
  invoke.mockImplementation(async command => {if (command === "pipeline_index") throw "Index failed"; return {available:false};});
  render(<App />); at("Search");
  await userEvent.click(await screen.findByRole("button", {name:"Re-index"}));
  expect(screen.getByRole("link", {name:"Manage Data"})).toHaveAttribute("aria-current", "page");
  const folders = screen.getByRole("region", {name:"Folders"});
  expect(await within(folders).findByRole("alert")).toHaveTextContent("Re-index did not finish: Index failed");
  await userEvent.click(screen.getByRole("link", {name:"Search"}));
  expect(screen.queryByText(/Re-index did not finish/)).not.toBeInTheDocument();
});

it("A7 bundles Inter with OFL notices and permits only local styles and fonts", async () => {
  const {readFileSync} = await import("node:fs");
  const css = readFileSync("src/style.css", "utf8");
  expect(css).toContain('@import "@fontsource/inter/400.css"');
  expect(css).toContain('@import "@fontsource/inter/600.css"');
  expect(css).toContain("font-family: Inter, system-ui, sans-serif");
  expect(css).toContain("gap: 12px");
  expect(css).toContain("@media (max-width: 719px)");
  expect(css).not.toMatch(/https?:\/\//);
  const csp = JSON.parse(readFileSync("src-tauri/tauri.conf.json", "utf8")).app.security.csp;
  expect(csp).toContain("default-src 'none'");
  expect(csp).toMatch(/(?:^|;\s*)style-src 'self'(?:;|$)/);
  expect(csp).toMatch(/(?:^|;\s*)font-src 'self'(?:;|$)/);
  const font = JSON.parse(readFileSync("node_modules/@fontsource/inter/package.json", "utf8"));
  expect(font.license).toBe("OFL-1.1");
  expect(readFileSync("node_modules/@fontsource/inter/LICENSE", "utf8")).toContain("SIL OPEN FONT LICENSE");
});

it("A7 keeps focus on the Settings answer-path select after an inline selection", async () => {
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:answerPin}});
  cloudInvoke.mockImplementation(async (command, args) => command === "answer_path_set" ? {...apiReady,default:args.path} : apiReady);
  render(<App />);
  at("Settings");
  const select = await screen.findByLabelText("Answer path");
  select.focus();
  await userEvent.selectOptions(select, "local");
  expect(select).toHaveFocus();
  expect(select).toHaveValue("local");
});

it("A7 attributes a cloud error finishing during indexing to Ask, then an index error to Manage Data", async () => {
  const asking = deferred();
  const indexing = deferred();
  cloudInvoke.mockResolvedValue(apiReady);
  let progress!: {onmessage: (value: unknown) => void};
  invoke.mockImplementation(async (command, args) => {
    if (command === "pipeline_index") {progress = args.progress; return indexing.promise;}
    return command === "pipeline_ask" ? asking.promise : {available:false};
  });
  render(<App />);
  await typeQuery();
  await userEvent.click(await screen.findByRole("button", {name:"Ask"}));
  at("Raw");
  await userEvent.type(await pathField(), "/docs");
  await userEvent.click(screen.getByRole("button", {name:"Index folder"}));
  await act(async () => asking.resolve({kind:"cloud_error",message:"Cloud unavailable"}));
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  await userEvent.click(screen.getByRole("link", {name:"Search"}));
  expect(screen.getByRole("alert")).toHaveTextContent("Cloud unavailable");
  await act(async () => progress.onmessage({completed:1,failed:0,skipped:0,total:2,path:"fixture.txt"}));
  expect(screen.getByRole("alert")).toHaveTextContent("Cloud unavailable");
  expect(screen.queryByText(/1\/2 · 1 indexed/)).not.toBeInTheDocument();
  at("Raw");
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(screen.getByRole("status")).toHaveTextContent("1/2 · 1 indexed");
  await userEvent.click(screen.getByRole("link", {name:"Search"}));
  await act(async () => indexing.resolve(Promise.reject("Index unavailable")));
  expect(screen.getByRole("alert")).toHaveTextContent("Cloud unavailable");
  expect(screen.queryByText(/Index unavailable/)).not.toBeInTheDocument();
  at("Raw");
  expect(within(screen.getByRole("region", {name:"Folders"})).getByRole("alert")).toHaveTextContent("Re-index did not finish: 1 indexed, 0 skipped, 0 failed, 2 total; Index unavailable");
});

it.each(["chooser", "cloud recovery", "automatic consent recovery"])("A7 reopens active API setup from Search via %s", async origin => {
  const fresh = {...apiReady,default:null,api_key:{enabled:false,provider:null,key_present:false,key_last4:null},consent_current:false};
  cloudInvoke.mockImplementation(async command => command === "api_key_disclosure"
    ? {version:"current",strings:["Title", "Transfer", "Billing", "Removal", "I understand"]}
    : origin === "chooser" ? fresh : apiReady);
  invoke.mockImplementation(async command => command === "pipeline_ask"
    ? {kind:"cloud_error",reason:origin === "automatic consent recovery" ? "consent_required" : "quota",message:"Cloud unavailable"}
    : {available:false});
  render(<App />); at("Search");
  if (origin !== "chooser") await typeQuery();
  if (origin !== "chooser") await userEvent.click(await screen.findByRole("button", {name:"Ask"}));
  const trigger = () => screen.getByRole("button", {name:origin === "chooser" ? "Set up" : "Use your Anthropic or OpenAI API key"});
  if (origin !== "automatic consent recovery") await userEvent.click(await screen.findByRole("button", {name:origin === "chooser" ? "Set up" : "Use your Anthropic or OpenAI API key"}));
  expect(await screen.findByLabelText("Provider")).toHaveFocus();
  await userEvent.click(screen.getByRole("link", {name:"Search"}));
  await userEvent.click(trigger());
  expect(screen.getByRole("link", {name:"Settings"})).toHaveAttribute("aria-current", "page");
  const answers = screen.getByRole("region", {name:"Answers"});
  expect(within(answers).getByRole("dialog")).toBeVisible();
  expect(screen.getByLabelText("Provider")).toHaveFocus();
  await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
  expect(trigger()).toHaveFocus();
});

it.each(["stored disabled key", "credential cleanup", "non-revoked app", "revoked app", "fresh"])("A7 first-run privacy respects %s", async state => {
  cloudInvoke.mockResolvedValue({...apiReady,default:null,api_key:{...apiReady.api_key,enabled:false,key_present:state === "stored disabled key"},cleanup_pending:state === "credential cleanup"});
  appInvoke.mockResolvedValue(appStatus(state.includes("app") ? [{...connectedApp,revoked:state === "revoked app"}] : []));
  render(<App />); at("Search");
  await screen.findByRole("complementary", {name:"How should vectorAIz write answers?"});
  await waitFor(() => expect(appInvoke).toHaveBeenCalledWith("app_status", undefined));
  expect(!!screen.queryByText(/Everything stays on this computer/)).toBe(state === "fresh" || state === "revoked app");
});

it("A8 no_answer keeps the local chooser and model acquisition offers in Settings", async () => {
  cloudInvoke.mockResolvedValue({...apiReady, default:null, api_key:{...apiReady.api_key,enabled:false,key_present:false}});
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"none"},offer:[answerTier]});
  invoke.mockImplementation(async command => command === "pipeline_ask" ? {kind:"no_answer"} : {available:false});
  render(<App />);
  await typeQuery();
  await userEvent.click(await screen.findByRole("button", {name:"Ask"}));
  await userEvent.click(await screen.findByRole("button", {name:"Add answer model"}));
  expect(screen.getByRole("link", {name:"Settings"})).toHaveAttribute("aria-current", "page");
  const offers = screen.getAllByRole("button", {name:/^Add answer model · /});
  expect(offers).toHaveLength(1);
  expect(offers[0]).toHaveFocus();
  expect(screen.getByRole("region", {name:"Models"})).toContainElement(offers[0]);
  expect(at("Settings").getByRole("button", {name:"Add answer model"})).toBeInTheDocument();
});


it.each([
  [String.raw`\\?\C:\folder`, String.raw`C:\folder`, "folder"],
  [String.raw`C:\Users\Max\Documents`, String.raw`C:\Users\Max\Documents`, "Documents"],
  [String.raw`\\?\UNC\server\share`, String.raw`\\server\share`, "share"],
  [String.raw`\\?\UNC\server\share\folder`, String.raw`\\server\share\folder`, "folder"],
  ["/Users/max/Documents/", "/Users/max/Documents/", "Documents"],
])("A8 folder summary normalizes %s in both views", async (folder, path, name) => {
  expect(readableFolder(folder)).toEqual({path, name});
  modelsInvoke.mockResolvedValue({...readyModels,last_indexed_folder:folder});
  render(<App />); at("Search");
  expect(await screen.findByTitle(path)).toHaveTextContent(name);
  expect(screen.getByTitle(path).textContent).toBe(name);
  expect(within(at("Published").getByRole("table", { name: "Indexed folder" })).getByText(path)).toBeInTheDocument();
  expect(await pathField()).toHaveValue(path);
  expect(screen.queryByText(/\\\\\?\\/)).not.toBeInTheDocument();
  invoke.mockImplementation(async command => command === "pipeline_index" ? {completed:2,skipped:1,failed:0,total:3} : {available:false});
  await userEvent.click(screen.getByRole("button", {name:"Index folder"}));
  await waitFor(() => expect(screen.getByRole("button", {name:"Index folder"})).toBeEnabled());
  at("Search");
  expect(screen.getByTitle(path).textContent).toBe(`${name} · 3`);
});
it("A8 omits an unknown library summary and does not invent a count", async () => {
  const {container} = render(<App />);
  await waitFor(() => expect(modelsInvoke).toHaveBeenCalled());
  expect(container.querySelector(".library-summary")).toBeNull();
});
it.each([null, "local", "api_key"] as const)("A8 chooser reflects selected source %s in Ask and Answers", async source => {
  cloudInvoke.mockResolvedValue({...apiReady, default:source});
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:answerPin}});
  render(<App />);
  await waitFor(() => expect(cloudInvoke).toHaveBeenCalled());
  for (const view of ["Search", "Settings"] as const) {
    at(view);
    expect(!!screen.queryByRole("complementary", {name:"How should vectorAIz write answers?"})).toBe(source === null);
    if (view === "Settings" && source === "local") expect(screen.getByText("Answered on this computer")).toBeInTheDocument();
    if (view === "Settings" && source === "api_key") expect(screen.getByRole("complementary", {name:"Answers with your API key"})).toHaveTextContent("Anthropic");
  }
});
it.each([null, "local", "api_key"] as const)("A8 Search and Ask survive every client state with source %s", async source => {
  for (const client of [null, {...connectedApp,app:"claude_desktop"}, connectedApp, {...connectedApp,revoked:true}]) {
    cloudInvoke.mockResolvedValue({...apiReady,default:source});
    appInvoke.mockResolvedValue(appStatus(client ? [client] : []));
    invoke.mockImplementation(async command => command === "pipeline_ask" ? {kind:source ? "answer" : "no_answer",text:"answer"} : {available:false});
    render(<App />);
    await typeQuery();
    await waitFor(() => expect(screen.getByRole("button", {name:"Ask"})).toBeEnabled());
    await userEvent.click(screen.getByRole("button", {name:"Ask"}));
    expect(screen.getByRole("button", {name:"Search"})).toBeEnabled();
    expect(screen.getByRole("button", {name:"Ask"})).toBeEnabled();
    expect(!!screen.queryByRole("complementary", {name:"How should vectorAIz write answers?"})).toBe(!source);
    expect(within(screen.getByRole("region", {name:"Search"})).queryByText(/^Connected to/)).not.toBeInTheDocument();
    cleanup();
  }
});
it("A8 a stale no_answer cannot override a newly selected source", async () => {
  cloudInvoke.mockImplementation(async command => command === "answer_path_set" ? {...apiReady, default:"local"} : {...apiReady,default:null});
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:answerPin}});
  invoke.mockImplementation(async command => command === "pipeline_ask" ? {kind:"no_answer"} : {available:false});
  render(<App />);
  await typeQuery();
  await userEvent.click(await screen.findByRole("button", {name:"Ask"}));
  await userEvent.click(await screen.findByRole("button", {name:"Use on this computer"}));
  for (const view of ["Search", "Settings"] as const) {
    at(view);
    expect(screen.queryByRole("complementary", {name:"How should vectorAIz write answers?"})).not.toBeInTheDocument();
  }
});
it.each(["cancel", "failure"])("A8 local chooser survives offers and acquisition %s in one session", async outcome => {
  cloudInvoke.mockResolvedValue({...apiReady,default:null});
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"none"},offer:[answerTier]});
  const acquisition = deferred();
  invoke.mockImplementation(command => command === "pipeline_ask" ? Promise.resolve({kind:"no_answer"}) : command === "answer_add" ? acquisition.promise : Promise.resolve({available:false}));
  render(<App />);
  await typeQuery();
  await userEvent.click(await screen.findByRole("button", {name:"Add answer model"}));
  expect(at("Settings").getByRole("button", {name:"Add answer model"})).toBeInTheDocument();
  at("Models");
  expect(screen.getAllByText(/uses about 4.0 GB/).length).toBeGreaterThan(0);
  await userEvent.click(await screen.findByRole("button", {name:/^Add answer model · /}));
  if (outcome === "cancel") await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
  await act(async () => { if (outcome === "failure") acquisition.reject("Download failed"); else acquisition.resolve(undefined); });
  if (outcome === "failure") expect(screen.getByText("Download failed")).toBeInTheDocument();
  at("Search");
  await userEvent.click(screen.getByRole("button", {name:"Ask"}));
  await userEvent.click(screen.getByRole("button", {name:"Add answer model"}));
  expect(at("Settings").getByRole("button", {name:"Add answer model"})).toBeInTheDocument();
  at("Models");
  expect(screen.getAllByText(/uses about 4.0 GB/).length).toBeGreaterThan(0);
});

it("A8 uses only a known document count from existing indexing progress", async () => {
  let folder: string | undefined;
  modelsInvoke.mockImplementation(async () => ({...readyModels,last_indexed_folder:folder}));
  invoke.mockImplementation(async (command, args) => {
    if (command === "pipeline_index") {
      folder = "/Users/max/Documents";
      args.progress.onmessage({completed:2,failed:0,skipped:1,total:3,path:"last.txt"});
      return {completed:2,failed:0,skipped:1,total:3};
    }
    return {available:false};
  });
  render(<App />);
  await userEvent.type(await pathField(), "/Users/max/Documents");
  await userEvent.click(screen.getByRole("button", {name:"Index folder"}));
  await waitFor(() => expect(screen.getByRole("button", {name:"Index folder"})).toBeEnabled());
  at("Search");
  expect(await screen.findByTitle("/Users/max/Documents")).toHaveTextContent("Documents · 3");
});

it.each(["anthropic", "openai"] as const)("A8 %s setup confirms before entry, discards Cancel/failed save, reuses saved approval, and reviews after Stop", async provider => {
  const name = provider === "anthropic" ? "Anthropic" : "OpenAI";
  let state = {...apiReady, default:null as string | null, consent_current:false, consent_provider:undefined as string | undefined, api_key:{enabled:false,provider:null as string | null,key_present:false,key_last4:null as string | null}};
  let fail = true;
  cloudInvoke.mockImplementation(async command => {
    if (command === "api_key_disclosure") return {version:"current",strings:[`Use your ${name} API key`, "Transfer", "Billing", "Removal", `Use ${name}`]};
    if (command === "api_key_set") {
      if (fail) return {kind:"cloud_error",reason:"key_rejected",message:"That key was not accepted."};
      state = {...state,default:"api_key",consent_current:true,consent_provider:provider,api_key:{enabled:true,provider,key_present:true,key_last4:"1234"}};
    }
    if (command === "api_key_stop") state = {...state,default:null,consent_current:false,consent_provider:undefined,api_key:{...state.api_key,enabled:false,key_present:false,key_last4:null}};
    return state;
  });
  render(<App />); at("Search");
  await userEvent.click(await screen.findByRole("button", {name:"Set up"}));
  await userEvent.selectOptions(screen.getByLabelText("Provider"),provider);
  expect(screen.queryByLabelText("API key")).not.toBeInTheDocument();
  await userEvent.click(await screen.findByRole("button", {name:`Use ${name}`}));
  await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
  expect(modelsInvoke).toHaveBeenCalledWith("models_cancel", {kind:"cloud_setup"});
  await userEvent.click(await screen.findByRole("button", {name:"Set up"}));
  await userEvent.selectOptions(screen.getByLabelText("Provider"),provider);
  expect(screen.queryByLabelText("API key")).not.toBeInTheDocument();
  await userEvent.click(await screen.findByRole("button", {name:`Use ${name}`}));
  await userEvent.type(screen.getByLabelText("API key"),"sk-test-1234");
  await userEvent.click(screen.getByRole("button", {name:"Check and save key"}));
  expect(await screen.findByText("That key was not accepted.")).toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
  await userEvent.click(await screen.findByRole("button", {name:"Set up"}));
  await userEvent.selectOptions(screen.getByLabelText("Provider"),provider);
  expect(screen.queryByLabelText("API key")).not.toBeInTheDocument();
  await userEvent.click(await screen.findByRole("button", {name:`Use ${name}`}));
  await userEvent.type(screen.getByLabelText("API key"),"sk-test-1234");
  fail = false;
  await userEvent.click(screen.getByRole("button", {name:"Check and save key"}));
  expect(await screen.findByText(/Your key is stored/)).toBeInTheDocument();
  cleanup(); render(<App />);
  await userEvent.click(await at("Settings").findByRole("button", {name:"Replace key"}));
  expect(await screen.findByLabelText("API key")).toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
  await userEvent.click(at("Settings").getByRole("button", {name:`Stop using ${name}`}));
  cleanup(); render(<App />);
  await userEvent.click(await at("Settings").findByRole("button", {name:"Review and confirm"}));
  expect(await screen.findByRole("button", {name:`Use ${name}`})).toBeInTheDocument();
  expect(screen.queryByLabelText("API key")).not.toBeInTheDocument();
}, 15_000);

it("A8 confirming a different provider leaves the streamed saved-provider answer running", async () => {
  const pending = deferred();
  let tokens: {onmessage:(t:string)=>void} | undefined;
  cloudInvoke.mockImplementation(async command => command === "api_key_disclosure" ? {version:"current",strings:["Use your OpenAI API key","Transfer","Billing","Removal","Use OpenAI"]} : apiReady);
  invoke.mockImplementation(async (command,args) => {
    if (command === "pipeline_ask") {tokens = args.tokens; tokens!.onmessage("First"); return pending.promise;}
    return {available:false};
  });
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(cloudInvoke).toHaveBeenCalledWith("cloud_status",undefined));
  await userEvent.click(screen.getByRole("button", {name:"Ask"}));
  expect(await screen.findByText("First")).toBeInTheDocument();
  await userEvent.click(at("Settings").getByRole("button", {name:"Change provider"}));
  await userEvent.click(await screen.findByRole("button", {name:"Use OpenAI"}));
  expect(await screen.findByLabelText("API key")).toBeInTheDocument();
  await act(async () => {tokens!.onmessage(" second");});
  expect(at("Search").getByText("First second")).toBeInTheDocument();
  expect(screen.getByRole("button", {name:"Cancel answer"})).toBeInTheDocument();
  expect(modelsInvoke.mock.calls.some(([command,args]) => command === "models_cancel" && args?.kind === "cloud")).toBe(false);
  await act(async () => pending.resolve({kind:"answer",text:"Final",answered_by:"anthropic"}));
  expect(screen.getByText("Final")).toBeInTheDocument();
});
it.each(["anthropic", "openai"] as const)("A8 stale %s consent Cancel keeps Ask reopening review; confirming restores the saved key without entry", async provider => {
  const name = provider === "anthropic" ? "Anthropic" : "OpenAI";
  let current = false;
  const state = () => ({...apiReady,consent_current:current,api_key:{...apiReady.api_key,provider}});
  cloudInvoke.mockImplementation(async command => {
    if (command === "api_key_disclosure") return {version:"current",strings:[`Use your ${name} API key`,"Transfer","Billing","Removal",`Use ${name}`]};
    if (command === "api_key_confirm") current = true;
    return state();
  });
  invoke.mockImplementation(async command => command === "pipeline_ask" ? current ? {kind:"answer",text:"Saved key works",answered_by:provider} : {kind:"cloud_error",reason:"consent_required"} : {available:false});
  render(<App />);
  await typeQuery();
  await waitFor(() => expect(cloudInvoke).toHaveBeenCalled());
  await userEvent.click(screen.getByRole("button", {name:"Ask"}));
  await userEvent.click(await screen.findByRole("button", {name:"Cancel"}));
  expect(current).toBe(false);
  await userEvent.click(screen.getByRole("button", {name:"Ask"}));
  expect(screen.queryByLabelText("API key")).not.toBeInTheDocument();
  await userEvent.click(await screen.findByRole("button", {name:`Use ${name}`}));
  expect(current).toBe(true);
  await userEvent.click(screen.getByRole("button", {name:"Cancel"}));
  await userEvent.click(screen.getByRole("button", {name:"Ask"}));
  expect(await screen.findByText("Saved key works")).toBeInTheDocument();
  expect(cloudInvoke.mock.calls.some(([command]) => command === "api_key_set")).toBe(false);
});

it("A8 Answers and Models keep their related controls in shared action rows", async () => {
  cloudInvoke.mockImplementation(async command => command === "api_key_disclosure" ? {version:"current",strings:["Title","Transfer","Billing","Removal","Use OpenAI"]} : apiReady);
  modelsInvoke.mockResolvedValue({...readyModels,answer:{state:"ready",pin:answerPin}});
  render(<App />);
  const replace = await at("Settings").findByRole("button", {name:"Replace key"});
  const row = replace.parentElement!;
  expect(row).toHaveClass("actions");
  expect(row).toContainElement(screen.getByRole("button", {name:"Change provider"}));
  expect(row).toContainElement(screen.getByRole("button", {name:"Stop using Anthropic"}));
  at("Models");
  expect(screen.getByRole("button", {name:"Use a smaller model"}).parentElement).toBe(screen.getByRole("button", {name:"Turn off"}).parentElement);
  at("Settings");
  await userEvent.click(screen.getByRole("button", {name:"Change provider"}));
  const confirm = await screen.findByRole("button", {name:"Use OpenAI"});
  expect(confirm.parentElement).toHaveClass("actions");
  expect(confirm.parentElement).toContainElement(screen.getByRole("button", {name:"Cancel"}));
  await userEvent.click(confirm);
  expect(screen.getByRole("button", {name:"Check and save key"}).parentElement).toBe(screen.getByRole("button", {name:"Cancel"}).parentElement);
});

it("A8 a backend consent refusal while selecting an apparently current saved key opens disclosure", async () => {
  cloudInvoke.mockImplementation(async command => {
    if (command === "answer_path_set") throw "consent_required";
    if (command === "api_key_disclosure") return {version:"new",strings:["Use your Anthropic API key","Transfer","Billing","Removal","Use Anthropic"]};
    return {...apiReady,default:null};
  });
  render(<App />); at("Search");
  await userEvent.click(await screen.findByRole("button", {name:"Use your API key"}));
  expect(await screen.findByRole("button", {name:"Use Anthropic"})).toBeInTheDocument();
  expect(screen.queryByLabelText("API key")).not.toBeInTheDocument();
});

const firstRunBrand = "vectorAIz is made by ai.market. It is free and source-available (Elastic License 2.0), and your documents stay on this computer. If you choose, you can list data for sale on ai.market: listing is free, and ai.market earns a 5% commission only when a listing sells.";

it("B2 shows the exact branding paragraph once on first run, without repeating on Search or restart", async () => {
  const mounted = render(<App />);
  await typeQuery();
  expect(await screen.findAllByText(firstRunBrand)).toHaveLength(1);
  await userEvent.click(screen.getByRole("button", {name:"Ask"}));
  expect(screen.queryByText(firstRunBrand)).not.toBeInTheDocument();
  at("Settings"); at("Search");
  expect(screen.queryByText(firstRunBrand)).not.toBeInTheDocument();
  mounted.unmount();
  render(<App />); at("Search");
  await screen.findByText(/Your library is ready to search/);
  expect(screen.queryByText(firstRunBrand)).not.toBeInTheDocument();
});

it("B2 shows branding after the first search model becomes ready", async () => {
  modelsInvoke.mockResolvedValue(missingModels);
  render(<App />); at("Search");
  await screen.findByText("Search model needed: download or import it first.");
  expect(screen.queryByText(firstRunBrand)).not.toBeInTheDocument();
  at("Settings");
  modelsInvoke.mockResolvedValue(readyModels);
  await act(async () => { modelEvents.callback?.(); });
  expect(localStorage.getItem("vectoraiz.brand-introduction-seen")).toBeNull();
  at("Search");
  expect(await screen.findAllByText(firstRunBrand)).toHaveLength(1);
  at("Raw"); at("Search");
  expect(screen.queryByText(firstRunBrand)).not.toBeInTheDocument();
});

it.each(["indexed library", "API key", "connected app"])("B2 omits the first-run branding for an existing %s", async state => {
  if (state === "indexed library") modelsInvoke.mockResolvedValue({...readyModels,last_indexed_folder:"/docs"});
  if (state === "API key") cloudInvoke.mockResolvedValue(apiReady);
  if (state === "connected app") appInvoke.mockResolvedValue(appStatus([connectedApp]));
  render(<App />); at("Search");
  await waitFor(() => expect(appInvoke).toHaveBeenCalledWith("app_status", undefined));
  expect(screen.queryByText(firstRunBrand)).not.toBeInTheDocument();
});

it.each(["\n", "\r\n"])("B3 extracts the licence name with %j line endings", lineEnding => {
  expect(licenceName(` \tElastic License 2.0 (ELv2) \t${lineEnding}Licence body`)).toBe("Elastic License 2.0 (ELv2)");
});

it("B3 shows the repository licence, current version, owner and bundled notices in About", async () => {
  const {readFileSync} = await import("node:fs");
  const licence = readFileSync("../LICENSE", "utf8").split("\n")[0].trim();
  invoke.mockImplementation(async command => command === "third_party_notices" ? "Bundled dependency notices" : {available:false});
  render(<App />);
  const about = within(at("About").getByRole("region", {name:"About"}));
  expect(about.getByText("vectorAIz")).toHaveTextContent("vectorAIz by ai.market");
  expect(about.getByText(`Version ${version}`)).toBeVisible();
  expect(about.getByText(licence)).toBeVisible();
  await userEvent.click(about.getByRole("button", {name:"Third-party notices"}));
  expect(invoke).toHaveBeenCalledWith("third_party_notices", undefined);
  expect(await about.findByLabelText("Third-party notices")).toHaveTextContent("Bundled dependency notices");
});

it("B3 cancels webview navigation and sends the canonical link through the native external opener", async () => {
  render(<App />);
  const about = within(at("About").getByRole("region", {name:"About"}));
  const link = about.getByRole("link", {name:"https://ai.market/vectoraiz"});
  expect(link).toHaveAttribute("href", "https://ai.market/vectoraiz");
  const click = new MouseEvent("click", {bubbles:true,cancelable:true});
  await act(async () => { link.dispatchEvent(click); });
  expect(click.defaultPrevented).toBe(true);
  expect(invoke).toHaveBeenCalledWith("open_product_page", undefined);
});

it.each(["open_product_page", "third_party_notices"])("B3 reports %s failures in About", async command => {
  invoke.mockImplementation(async name => { if (name === command) throw "Could not open"; return {available:false}; });
  render(<App />);
  const about = within(at("About").getByRole("region", {name:"About"}));
  await userEvent.click(command === "open_product_page" ? about.getByRole("link") : about.getByRole("button", {name:"Third-party notices"}));
  expect(await about.findByRole("alert")).toHaveTextContent("Could not open");
});

it("announces managed listing denial while keeping local library controls usable", async () => {
  invoke.mockImplementation(async (command: string) => command === "listing_status"
    ? {available: false, listing_authority_preview_v1: false, code: "POLICY_DENIED", reason: "Listing is disabled by your organisation. Contact IT."}
    : {available: false});
  render(<App />);
  at("About");
  const listing = screen.getByRole("region", {name: "Listing availability"});
  expect(await within(listing).findByText("Listing is disabled by your organisation. Contact IT.")).toBeInTheDocument();
  expect(within(listing).getByText("Local indexing, search and answers remain available.")).toBeInTheDocument();
  expect(within(listing).queryByRole("button")).not.toBeInTheDocument();
  expect(at("Raw").getByRole("button", {name: "Index folder"})).toBeInTheDocument();
});

it("fails closed when listing availability cannot be read", async () => {
  invoke.mockImplementation(async (command: string) => {
    if (command === "listing_status") throw new Error("unreadable");
    return {available: false};
  });
  render(<App />);
  at("About");
  expect(await screen.findByText("Listing availability could not be checked. Try reopening Settings.")).toBeInTheDocument();
  expect(screen.queryByRole("button", {name: "Prepare listing"})).not.toBeInTheDocument();
});


it("keeps the test switch marker visible across desktop views, including managed denial", async () => {
  invoke.mockImplementation(async (command: string) => command === "listing_status"
    ? {listing_authority_preview_v1: true, test_switch_on: true, code: "POLICY_DENIED", reason: "Denied"}
    : {available: false});
  render(<App />);
  expect(await screen.findByText("Test switch on — listing review preview")).toBeInTheDocument();
  at("Settings");
  expect(screen.getByText("Test switch on — listing review preview")).toBeInTheDocument();
  expect(screen.queryByRole("button", {name: "Review what your buyer receives"})).not.toBeInTheDocument();
  at("Search");
  expect(screen.getByText("Test switch on — listing review preview")).toBeInTheDocument();
});

it("omits the test switch marker when the switch is off", async () => {
  mockListing();
  render(<App />);
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("listing_status", undefined));
  expect(screen.queryByText("Test switch on — listing review preview")).not.toBeInTheDocument();
});


it("shows every preparation refusal before rebuild and blocks until all are excluded", async () => {
  mockListing();
  const original = invoke.getMockImplementation()!;
  const refusals = ["unsupported relationship type at word/_rels/document.xml.rels/rId7", "embedded/legacy binary object refused at ppt/embeddings/oleObject1.bin", "Office 2016 chartEx is unsupported at word/document.xml/Choice[1]"];
  invoke.mockImplementation((command, args) => command === "listing_sources" ? Promise.resolve({pack_id: listingCurrent.pack_id, protected_columns: [], sources: refusals.map((refusal, index) => ({source: `refused-${index}.docx`, artifact: `originals-0001.zip!document-${index}.docx`, format: "docx", supported: false, refusal: `This Office file cannot be safely prepared for listing: ${refusal}`})).concat([{source:"good.md",artifact:"originals-0001.zip!document-4.md",format:"md",supported:true,refusal:""}])}) : original(command,args));
  const region = within(await openListing());
  for (const refusal of refusals) expect(await region.findByText(content => content.includes(refusal))).toBeVisible();
  for (let index = 0; index < 3; index++) {
    expect(region.getByRole("button", {name:"Rebuild purchaser preview"})).toBeDisabled();
    await userEvent.click(region.getByRole("checkbox", {name:new RegExp(`Include refused-${index}`)}));
  }
  expect(region.getByRole("button", {name:"Rebuild purchaser preview"})).toBeEnabled();
  expect(invoke.mock.calls.some(([command]) => command === "listing_rebuild")).toBe(false);
});

it("displays and searches specific delivered warnings including removed locations", async () => {
  mockListing();
  const original = invoke.getMockImplementation()!;
  const warnings = ["document.xlsx!xl/workbook.xml/{http://schemas.openxmlformats.org/spreadsheetml/2006/main}sheets[1]/{http://schemas.openxmlformats.org/spreadsheetml/2006/main}sheet[2]/@{}state: hidden sheet kept hidden", "document.pptx!ppt/charts/chart1.xml: retained static chart caches may be stale; review every cached string and value", "document.docx!word/comments.xml: removed Office carrier", "document.docx!word/document.xml: removed Office private/active carrier", "document.pptx!ppt/charts/chart1.xml: removing themeOverride may change chart colours", "document.docx!docMetadata/LabelInfo.xml: removed Office carrier", "document.docx!word/document.xml: removed Word field instruction"];
  invoke.mockImplementation(async (command, args) => command === "listing_rebuild" ? {current:listingCurrent,review:{...listingFixture(),warnings}} : original(command,args));
  const region = within(await openListing());
  await userEvent.click(await region.findByRole("checkbox", {name:/Include unsupported.pdf/}));
  await userEvent.click(region.getByRole("button", {name:"Rebuild purchaser preview"}));
  await region.findByRole("list", {name:"Delivered warnings"});
  for (const warning of warnings) expect(region.getByText(`Warning: ${warning}`)).toBeVisible();
  fireEvent.change(region.getByRole("searchbox", {name:"Search delivered inventory"}), {target:{value:"retained static chart caches"}});
  expect(region.getByText(`Warning: ${warnings[1]}`)).toBeVisible();
  expect(region.queryByText(`Warning: ${warnings[0]}`)).not.toBeInTheDocument();
});

it("confirms folder replacement, and cancel preserves the existing library", async () => {
  modelsInvoke.mockResolvedValue({...readyModels,last_indexed_folder:"C:/Existing library"});
  render(<App />); at("Search");
  await screen.findByTitle("C:/Existing library"); at("Raw");
  fireEvent.change(await pathField(), {target:{value:"C:/New library"}});
  await userEvent.click(screen.getByRole("button", {name:"Index folder"}));
  let dialog = within(screen.getByRole("dialog", {name:"Replace library folder?"}));
  expect(dialog.getByText("The documents in C:/Existing library will leave your library.")).toBeVisible();
  await userEvent.click(dialog.getByRole("button", {name:"Cancel"}));
  expect(invoke.mock.calls.some(([command]) => command === "pipeline_index")).toBe(false);
  expect(within(at("Published").getByRole("table", { name: "Indexed folder" })).getByText("C:/Existing library")).toBeVisible();
  at("Raw");
  await userEvent.click(screen.getByRole("button", {name:"Index folder"}));
  dialog = within(screen.getByRole("dialog", {name:"Replace library folder?"}));
  await userEvent.click(dialog.getByRole("button", {name:"Replace folder"}));
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("pipeline_index", expect.objectContaining({folder:"C:/New library"})));
});

it.each([String.raw`\\?\C:\folder\file.docx`, String.raw`\\?\UNC\server\share\file.docx`])("displays indexing progress without the device prefix: %s", async path => {
  invoke.mockImplementation(async (command, args) => {
    if (command === "pipeline_index") { args.progress.onmessage({completed:1,failed:0,skipped:0,total:1,path}); return {completed:1,skipped:0,failed:0,total:1}; }
    return {available:false};
  });
  render(<App />); at("Raw");
  fireEvent.change(await pathField(), {target:{value:"C:/folder"}});
  await userEvent.click(screen.getByRole("button", {name:"Index folder"}));
  expect(screen.getByRole("status")).toHaveTextContent(readableFolder(path).path);
  expect(screen.getByRole("status")).not.toHaveTextContent("\\\\?\\");
  expect(invoke).toHaveBeenCalledWith("pipeline_index",expect.objectContaining({folder:"C:/folder"}));
});

it("pages specific warnings and searches beyond the first warning page", async () => {
  mockListing(); const original = invoke.getMockImplementation()!;
  const warnings = Array.from({length:53}, (_, index) => `document.xlsx!xl/worksheets/part-${String(index + 1).padStart(6,"0")}.xml/{http://schemas.openxmlformats.org/spreadsheetml/2006/main}sheetData[1]/{http://schemas.openxmlformats.org/spreadsheetml/2006/main}row[1]/@{}hidden: hidden row kept hidden`);
  invoke.mockImplementation(async (command,args) => command === "listing_rebuild" ? {current:listingCurrent,review:{...listingFixture(),warnings}} : original(command,args));
  const region = within(await openListing());
  await userEvent.click(await region.findByRole("checkbox", {name:/Include unsupported.pdf/}));
  await userEvent.click(region.getByRole("button", {name:"Rebuild purchaser preview"}));
  await region.findByRole("list", {name:"Delivered warnings"});
  expect(region.queryByText(`Warning: ${warnings[52]}`)).not.toBeInTheDocument();
  await userEvent.click(region.getByRole("button", {name:"More warnings"}));
  expect(region.getByText(`Warning: ${warnings[52]}`)).toBeVisible();
  fireEvent.change(region.getByRole("searchbox", {name:"Search delivered inventory"}), {target:{value:"part-000053.xml"}});
  expect(region.getByText(`Warning: ${warnings[52]}`)).toBeVisible();
  expect(region.getByRole("button", {name:"Previous warnings"})).toBeDisabled();
});

it("Ask Re-index confirms replacement before indexing a different input folder", async () => {
  modelsInvoke.mockResolvedValue({...readyModels,needs_reindex:true,last_indexed_folder:"C:/Existing library"});
  render(<App />); at("Search");
  await screen.findByTitle("C:/Existing library"); at("Raw");
  fireEvent.change(await pathField(), {target:{value:"C:/New library"}});
  await userEvent.click(screen.getByRole("link", {name:"Search"}));
  await userEvent.click(screen.getByRole("button", {name:"Re-index"}));
  const dialog = within(screen.getByRole("dialog", {name:"Replace library folder?"}));
  expect(dialog.getByText("The documents in C:/Existing library will leave your library.")).toBeVisible();
  expect(invoke.mock.calls.some(([command]) => command === "pipeline_index")).toBe(false);
  await userEvent.click(dialog.getByRole("button", {name:"Replace folder"}));
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("pipeline_index", expect.objectContaining({folder:"C:/New library"})));
});

it("keeps failed file names and OCR reasons after later successful files and counts remaining failures", () => {
  const result = formatIndexProgress({completed: 6, failed: 4, infrastructure_failed: 0, infrastructure_examples: [], skipped: 0, total: 10, path: "/source/z-good.txt", failure_examples: ["/source/scanned-image-only.pdf: needs text recognition (OCR)", "bad.docx: corrupt ZIP", "empty.txt: document has no text"]});
  expect(result).toContain("scanned-image-only.pdf: needs text recognition (OCR)");
  expect(result).toContain("and 1 more");
});

function mockSourceList(truncated = false) {
  const paths = ["/reports/one.csv", "/reports/two.csv"];
  piiInvoke.mockImplementation(async (command, args) => {
    if (command === "pii_pick_folder") return "/reports";
    if (command === "pii_pick_files") return paths;
    if (command === "pii_resolve_paths") return { resolved: args.paths, rejected: [] };
    if (command === "pii_list_sources") return {
      files: paths.map(path => ({
        path, relative_path: path.split("/").pop(), kind: "csv", size_bytes: 100,
      })),
      truncated, total_files: truncated ? 5 : 2, total_bytes: truncated ? 500 : 200,
    };
    return null;
  });
}

it("selects a folder on Prepare Data and updates its stats as enumerated files are unchecked", async () => {
  mockSourceList(true);
  render(<App />);
  fireEvent.click(screen.getByRole("button", { name: /Index a folder/ }));
  const home = within(screen.getByRole("region", { name: "Prepare Data" }));
  const files = within(await home.findByRole("list", { name: "Selected files" }));
  expect(piiInvoke).toHaveBeenCalledWith("pii_list_sources", { paths: ["/reports"] });
  expect(home.getByRole("heading", { name: "Folder" }).closest("section")).toHaveTextContent("reports");
  expect(home.getByText("Files").closest("section")).toHaveTextContent("5 selected");
  expect(home.getByText("and 3 more files")).toBeVisible();
  expect(files.getByRole("checkbox", { name: "two.csv" })).toBeChecked();
  const first = files.getByRole("checkbox", { name: "one.csv" });
  fireEvent.click(first);
  expect(first).not.toBeChecked();
  expect(home.getByText("Files").closest("section")).toHaveTextContent("4 selected");
  expect(home.getByText(/4 files selected in reports/)).toHaveTextContent("400 B");
  fireEvent.click(home.getByRole("button", { name: "Index selected files" }));
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("pipeline_index",
    expect.objectContaining({ folder: "/reports", excludeFiles: ["/reports/one.csv"] })));
});

it("offers enabled inline actions for chosen files and indexes only checked files after download", async () => {
  mockSourceList();
  let downloaded = false;
  modelsInvoke.mockImplementation(async command => {
    if (command === "models_download") downloaded = true;
    return downloaded ? readyModels : missingModels;
  });
  render(<App />);
  fireEvent.click(screen.getByRole("button", { name: "Choose Files…" }));
  const zone = within(screen.getByRole("region", { name: "Folders" }));
  const download = await zone.findByRole("button", { name: "Download search model & index" });
  expect(download).toBeEnabled();
  expect(zone.getByRole("button", { name: "Clean personal data →" })).toBeEnabled();
  fireEvent.click(zone.getByRole("checkbox", { name: "two.csv" }));
  fireEvent.click(download);
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("pipeline_index",
    expect.objectContaining({ folder: "/reports", includeFiles: ["/reports/one.csv"] })));
  expect(downloaded).toBe(true);
});

it("carries chosen files into Prepare Data from the inline action", async () => {
  mockSourceList();
  render(<App />);
  fireEvent.click(screen.getByRole("button", { name: "Choose Files…" }));
  fireEvent.click(await screen.findByRole("button", { name: "Clean personal data →" }));
  expect(screen.getByRole("heading", { name: "Auto-Scrub PII" })).toBeVisible();
  expect(screen.getByText("/reports/one.csv")).toBeVisible();
  expect(screen.getByText("/reports/two.csv")).toBeVisible();
});

it("preserves scrubbed filenames by default and explains anonymous IDs", () => {
  render(<App />);
  fireEvent.click(screen.getByRole("link", { name: "Prepare Data" }));
  const name = "Replace all filenames with anonymous IDs";
  expect(screen.getByRole("checkbox", { name })).not.toBeChecked();
  fireEvent.mouseEnter(screen.getByRole("button", { name: "Info about " + name }));
  const bubble = screen.getByRole("group", { name });
  expect(bubble).toHaveTextContent("original names with -cleaned");
  expect(bubble).toHaveTextContent("Personal names and blocklist terms are scrubbed");
  expect(bubble).toHaveTextContent("dataset-000001, dataset-000002");
  fireEvent.click(within(bubble).getByRole("button", { name: /Learn more/ }));
  const rule = screen.getByRole("heading", { name }).closest("article");
  expect(rule).toHaveTextContent("[PERSON_001]_memo-cleaned.md");
  expect(rule).toHaveTextContent("dataset-000001.csv");
});

it("shows policy help on hover and focus and opens the matching rule from Learn more", async () => {
  render(<App />);
  fireEvent.click(screen.getByRole("link", { name: "Prepare Data" }));
  const name = "Corporate Blocklist";
  const trigger = screen.getByRole("button", { name: "Info about " + name });
  fireEvent.mouseEnter(trigger);
  expect(screen.getByRole("group", { name })).toHaveTextContent("maria_wh2");
  fireEvent.mouseLeave(trigger);
  expect(screen.queryByRole("group", { name })).toBeNull();
  act(() => trigger.focus());
  const bubble = within(screen.getByRole("group", { name }));
  expect(bubble.getByText(/always overrides the allowlist/)).toBeVisible();
  fireEvent.keyDown(trigger, { key: "Tab" });
  const learn = bubble.getByRole("button", { name: /Learn more/ });
  expect(learn).toHaveFocus();
  fireEvent.click(learn);
  const panel = within(screen.getByRole("region", { name: "Replacement Policy Reference" }));
  const rule = panel.getByRole("heading", { name }).closest("article");
  expect(rule).toHaveAttribute("data-active");
  expect(rule).toHaveFocus();
});

const aiConfig = {
  selected_sources: ["/reports/one.csv"], output_folder: "/clean",
  policy: {
    mode: "category_tags", blocklist_terms: ["wh2"], allowlist_terms: ["Brand"],
    locale: "fr-FR", strip_office_metadata: false, neutralize_filenames: true, column_actions: { Email: "keep", Private: "drop" },
  },
};

it.each(["saved", "pasted"])("prepares the AI guide and validates %s JSON before filling PII Studio", async source => {
  const user = userEvent.setup();
  const prompt = "Read ~/.vectoraiz/WORK_WITH_MY_AI.md and connect to ~/.vectoraiz/control.sock to help me configure and run vectorAIz.";
  const config = aiConfig;
  mockSourceList();
  const picker = piiInvoke.getMockImplementation()!;
  let blocked = true;
  piiInvoke.mockImplementation(async (command, args) => {
    if (command === "ai_control_start") return { prompt, guide_markdown: "Guide", state: { enabled: true } };
    if (command === "pii_scrub_preview") return {
      preview_id: args.policy.column_actions.key1 ? "overridden" : "initial",
      files_scanned: 1, files_skipped: 0, warnings: [], entity_counts: {}, sample_diffs: [],
      detected_columns: [
        { name: "Email", column_key: "key1", file_kind: "csv", entity_counts: {},
          action: args.policy.column_actions.key1 ?? args.policy.column_actions.Email ?? "replace" },
        { name: "Private", column_key: "key2", file_kind: "csv", entity_counts: {}, action: "drop" },
      ],
    };
    if (command === "pii_load_ai_handoff") return { found: true, config, modified_ms: 10 };
    if (command === "pii_resolve_paths" && args.validateOutput) {
      if (blocked) throw new Error("output_overlap");
      return { resolved: ["/canonical/one.csv", "/canonical/clean"], rejected: [] };
    }
    return picker(command, args);
  });
  render(<App />);
  fireEvent.click(screen.getByRole("link", { name: "Prepare Data" }));
  fireEvent.click(screen.getByRole("button", { name: "Work with my AI" }));
  const dialog = within(await screen.findByRole("region", { name: "Connect to My AI" }));
  fireEvent.click(dialog.getByRole("button", { name: "Copy one line" }));
  await dialog.findByText("Prompt copied.");
  expect(piiInvoke).toHaveBeenCalledWith("ai_control_start", { selectedSources: [], outputFolder: null });
  expect(await navigator.clipboard.readText()).toBe(prompt);
  const pastedJson = JSON.stringify(config);
  fireEvent.click(dialog.getByText("Browser AI and saved configuration"));
  if (source === "pasted") {
    fireEvent.change(dialog.getByLabelText("Paste JSON from browser AI"), { target: { value: pastedJson } });
  }
  const load = dialog.getByRole("button", { name: source === "pasted" ? "Apply" : "Load from my AI" });
  await user.click(load);
  expect(await dialog.findByRole("alert")).toHaveTextContent("outside your sources");
  expect(piiInvoke).toHaveBeenCalledWith("pii_load_ai_handoff", source === "pasted" ? { pastedJson } : undefined);
  expect(piiInvoke).toHaveBeenCalledWith("pii_resolve_paths", {
    paths: ["/reports/one.csv", "/clean"], validateOutput: true,
  });
  expect(screen.queryByText("/canonical/one.csv")).toBeNull();
  blocked = false;
  await user.click(load);
  expect(await within(await screen.findByRole("region", { name: "Folders" })).findByText("/canonical/one.csv")).toBeVisible();
  expect(screen.getByText("/canonical/clean")).toBeVisible();
  expect(screen.getByRole("radio", { name: "Category Tags" })).toBeChecked();
  expect(screen.getByRole("textbox", { name: "Corporate Blocklist" })).toHaveValue("wh2");
  expect(screen.getByRole("textbox", { name: "Protected Allowlist" })).toHaveValue("Brand");
  expect(screen.getByRole("combobox", { name: "Locale" })).toHaveValue("fr-FR");
  await user.click(screen.getByRole("button", { name: "Scan & Preview" }));
  const email = await screen.findByRole("combobox", { name: /Action for Email/ });
  expect(email).toHaveValue("keep");
  expect(screen.getByRole("combobox", { name: /Action for Private/ })).toHaveValue("drop");
  fireEvent.change(email, { target: { value: "replace" } });
  await user.click(screen.getByRole("button", { name: "Refresh preview" }));
  await waitFor(() => expect(piiInvoke).toHaveBeenCalledWith("pii_scrub_preview", expect.objectContaining({
    policy: expect.objectContaining({ column_actions: { Email: "keep", Private: "drop", key1: "replace" } }),
  })));
  expect(screen.getByRole("combobox", { name: /Action for Email/ })).toHaveValue("replace");
  expect(screen.getByRole("combobox", { name: /Action for Private/ })).toHaveValue("drop");
  await user.click(screen.getByRole("checkbox", { name: "one.csv" }));
  expect(screen.queryByRole("combobox", { name: /Action for Email/ })).toBeNull();
  await user.click(screen.getByRole("button", { name: "Scan & Preview" }));
  expect(await screen.findByRole("combobox", { name: /Action for Email/ })).toHaveValue("replace");
  expect(piiInvoke).toHaveBeenCalledWith("pii_scrub_preview", expect.objectContaining({
    sourceRoots: ["/reports/two.csv"],
    policy: expect.objectContaining({ column_actions: { Email: "keep", Private: "drop", key1: "replace" } }),
  }));
  await user.click(screen.getByRole("button", { name: "Choose Folder…" }));
  await screen.findByText("/reports");
  await user.click(screen.getByRole("button", { name: "Scan & Preview" }));
  expect(await screen.findByRole("combobox", { name: /Action for Email/ })).toHaveValue("replace");
  expect(piiInvoke).toHaveBeenCalledWith("pii_scrub_preview", expect.objectContaining({
    sourceRoots: ["/reports"], policy: expect.objectContaining({ column_actions: {} }),
  }));
});

async function watchAiConfig() {
  await act(async () => { fireEvent.click(screen.getByRole("link", { name: "Connect to My AI" })); });
  await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Copy one line" })); });
  await act(async () => { await vi.advanceTimersByTimeAsync(1500); });
}

it.each(["pre-existing", "already applied"])("ignores an unchanged %s AI file across watches but allows manual loads", async scenario => {
  mockSourceList();
  const picker = piiInvoke.getMockImplementation()!;
  const file = { found: true, config: aiConfig, modified_ms: Date.now() + (scenario === "pre-existing" ? -1000 : 60000) };
  piiInvoke.mockImplementation(async (command, args) => {
    if (command === "ai_control_start") return { prompt: "Connect", state: { enabled: true } };
    if (command === "pii_load_ai_handoff") return file;
    return picker(command, args);
  });
  render(<App />);
  vi.useFakeTimers();
  try {
    const manual = async () => {
      fireEvent.click(screen.getByText("Browser AI and saved configuration"));
      await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Load from my AI" })); });
      expect(screen.getByRole("textbox", { name: "Corporate Blocklist" })).toHaveValue("wh2");
    };
    if (scenario === "already applied") {
      await watchAiConfig();
      expect(screen.getByRole("textbox", { name: "Corporate Blocklist" })).toHaveValue("wh2");
    }
    for (let attempt = 0; attempt < 2; attempt++) {
      fireEvent.click(screen.getByRole("link", { name: "Prepare Data" }));
      fireEvent.change(screen.getByRole("textbox", { name: "Corporate Blocklist" }), { target: { value: "my edits" } });
      await watchAiConfig();
      expect(screen.getByRole("region", { name: "Connect to My AI" })).toBeVisible();
      fireEvent.click(screen.getByRole("link", { name: "Prepare Data" }));
      expect(screen.getByRole("textbox", { name: "Corporate Blocklist" })).toHaveValue("my edits");
    }
    expect(piiInvoke.mock.calls.filter(([name]) => name === "pii_load_ai_handoff")).toHaveLength(
      scenario === "pre-existing" ? 2 : 3,
    );
    fireEvent.click(screen.getByRole("link", { name: "Connect to My AI" }));
    await manual();
  } finally {
    vi.useRealTimers();
  }
});

it.each(["pii_load_ai_handoff", "pii_resolve_paths"])("discards automatic loads suspended in %s when authorization changes", async delayed => {
  const pending = deferred();
  const file = { found: true, config: aiConfig, modified_ms: Date.now() + 1000 };
  const paths = { resolved: ["/reports/one.csv", "/clean"], rejected: [] };
  piiInvoke.mockImplementation(async command => {
    if (command === "ai_control_start") return { prompt: "Connect", state: { enabled: true } };
    if (command === delayed) return pending.promise;
    if (command === "pii_load_ai_handoff") return file;
    if (command === "pii_resolve_paths") return paths;
    return null;
  });
  render(<App />);
  vi.useFakeTimers();
  try {
    await watchAiConfig();
    expect(piiInvoke.mock.calls.some(([name]) => name === delayed)).toBe(true);
    act(() => controlEvent.callback!({ payload: { enabled: true, agent_name: "Scout" } }));
    await act(async () => pending.resolve(delayed === "pii_load_ai_handoff" ? file : paths));
    expect(screen.getByRole("region", { name: "Connect to My AI" })).toBeVisible();
    fireEvent.click(screen.getByRole("link", { name: "Prepare Data" }));
    expect(screen.getByRole("textbox", { name: "Corporate Blocklist" })).toHaveValue("");
  } finally {
    vi.useRealTimers();
  }
});

it("opens Auto-Scrub PII from the six-link sidebar and exposes the available estate inventory", async () => {
  piiInvoke.mockResolvedValue({ resolved: [], rejected: [], rejection_reasons: [] });
  render(<App />);
  const nav = within(screen.getByRole("navigation", { name: "Main navigation" }));
  expect(nav.getAllByRole("link")).toHaveLength(6);
  fireEvent.click(nav.getByRole("link", { name: "Prepare Data" }));
  expect(screen.getByRole("heading", { name: "Auto-Scrub PII" })).toBeVisible();
  expect(screen.getByRole("button", { name: "Scan & Preview" })).toBeDisabled();
  const scrub = await screen.findByRole("tab", { name: "Auto-Scrub PII" });
  const estate = screen.getByRole("tab", { name: "Estate inventory" });
  expect(screen.getByRole("tabpanel", { name: "Auto-Scrub PII" })).toHaveAttribute("id", scrub.getAttribute("aria-controls"));
  fireEvent.keyDown(scrub, { key: "End" });
  expect(estate).toHaveFocus();
  expect(screen.getByRole("tabpanel", { name: "Estate inventory" })).toHaveAttribute("id", estate.getAttribute("aria-controls"));
  fireEvent.keyDown(estate, { key: "Home" });
  expect(scrub).toHaveFocus();
  fireEvent.keyDown(scrub, { key: "ArrowLeft" });
  expect(screen.getByRole("button", { name: "Start inventory" })).toBeVisible();
});

async function selectScrubSources() {
  render(<App />);
  fireEvent.click(screen.getByRole("link", { name: "Prepare Data" }));
  fireEvent.click(screen.getByRole("button", { name: "Choose Files…" }));
  await screen.findByText("/canonical/input.csv");
  fireEvent.click(screen.getByRole("button", { name: "Choose Clean Output Folder…" }));
  await screen.findByText("/output");
  fireEvent.click(screen.getByRole("button", { name: "Scan & Preview" }));
}

function mockScrubPicker() {
  piiInvoke.mockImplementation(async (command, args) => {
    if (command === "pii_list_sources") return {
      files: [{ path: "/canonical/input.csv", relative_path: "input.csv", kind: "csv", size_bytes: 100 }],
      total_files: 1, total_bytes: 100, truncated: false,
    };
    if (command === "pii_pick_files") return ["/input.csv"];
    if (command === "pii_resolve_paths") return {
      resolved: args.paths.length ? ["/canonical/input.csv"] : [], rejected: [], rejection_reasons: [],
    };
    if (command === "pii_pick_output_folder") return "/output";
    return null;
  });
  return piiInvoke.getMockImplementation()!;
}

it("resolves dropped sources locally and reports rejected paths with access guidance", async () => {
  vi.stubGlobal("__TAURI_INTERNALS__", {});
  piiInvoke.mockImplementation(async (command, args) => {
    if (command === "pii_list_sources") return {
      files: [{ path: "/canonical/data.csv", relative_path: "data.csv", kind: "csv", size_bytes: 100 }],
      total_files: 1, total_bytes: 100, truncated: false,
    };
    if (command === "pii_resolve_paths" && args.paths.length) return {
      resolved: ["/canonical/data.csv"], rejected: ["/blocked"],
      rejection_reasons: ["permission_denied. Check macOS System Settings > Privacy & Security > Files and Folders"],
    };
    return { resolved: [], rejected: [], rejection_reasons: [] };
  });
  render(<App />);
  fireEvent.click(screen.getByRole("link", { name: "Prepare Data" }));
  await waitFor(() => expect(dragEvents.size).toBe(1));
  act(() => dragEvents.forEach(callback => callback({ payload: { type: "drop", paths: ["/data.csv", "/blocked"] } })));
  expect(await screen.findByText("/canonical/data.csv")).toBeVisible();
  expect(screen.getByText(/blocked — permission_denied/)).toHaveTextContent("Files and Folders");
  expect(piiInvoke).toHaveBeenCalledWith("pii_resolve_paths", { paths: ["/data.csv", "/blocked"] });
});

it.each([
  [new Error("scrub_busy"), "A scan or export is already running."],
  ["preview_failed", "Could not scan the selected sources."],
  [new Error("Access denied"), "Access denied"],
] as const)("formats preview errors %s", async (cause, expected) => {
  const picker = mockScrubPicker();
  piiInvoke.mockImplementation(async (command, args) => {
    if (command === "pii_scrub_preview") throw cause;
    return picker(command, args);
  });
  await selectScrubSources();
  const alert = await screen.findByRole("alert");
  expect(alert).toHaveTextContent(expected);
  expect(alert).not.toHaveTextContent("Error:");
});

it.each(["event", "single leak", "delayed", "missing", "cancel returned false", "unmount", "timeout"])(
  "handles export progress and receipt reconciliation with %s", async (scenario) => {
  const picker = mockScrubPicker();
  piiInvoke.mockImplementation(async (command, args) => {
    if (command === "pii_scrub_preview") return {
      preview_id: "preview", files_scanned: 2, files_skipped: 0, warnings: [],
      entity_counts: {}, detected_columns: [], sample_diffs: [],
    };
    if (command === "pii_scrub_run") return { job_id: "active" };
    if (command === "pii_scrub_cancel") return false;
    if (command === "pii_scrub_receipt") {
      if (scenario === "timeout" || (scenario === "delayed" && !completed)) return null;
      if (scenario === "missing" || scenario === "cancel returned false") return {
        status: "done", zero_leak_readback_passed: true, remaining_leaks_count: 0,
        files_processed: 2, files_skipped: 0, columns_dropped_count: 0, office_metadata_stripped: false,
        tokens_replaced_by_kind: { PERSON: 3 }, error: null,
      };
      return {
        status: "failed", zero_leak_readback_passed: false, remaining_leaks_count: scenario === "single leak" ? 1 : 2,
        files_processed: 0, files_skipped: 0, columns_dropped_count: 0, office_metadata_stripped: false,
        tokens_replaced_by_kind: { PERSON: 3 }, error: "readback_failed: dataset-000004, column body",
      };
    }
    return picker(command, args);
  });
  let completed = false;
  await selectScrubSources();
  const run = screen.getByRole("button", { name: "Run Clean Export" });
  await waitFor(() => expect(run).toBeEnabled());
  fireEvent.click(run);
  const cancel = await screen.findByRole("button", { name: "Cancel" });
  await waitFor(() => expect(cancel).toBeEnabled());
  const emit = (job_id: string, phase: string) => act(() => scrubEvents.get("pii-scrub-progress")?.({
    payload: { job_id, phase, files_done: 1, files_total: 2, replacements_done: 3 },
  }));
  emit("unrelated", "done");
  expect(piiInvoke).not.toHaveBeenCalledWith("pii_scrub_receipt", expect.anything());
  emit("active", "verifying");
  expect(screen.getByRole("progressbar", { name: "Export progress" })).toHaveAttribute("value", "1");
  expect(screen.getByText("verifying · 1 / 2 files · 3 replacements")).toBeVisible();
  if (scenario === "unmount") {
    cleanup();
    expect(scrubEvents.size).toBe(0);
    expect(piiInvoke).toHaveBeenCalledWith("pii_scrub_cancel", { jobId: "active" });
    return;
  }
  if (scenario === "timeout") {
    vi.useFakeTimers();
    try {
      emit("active", "failed");
      await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
    } finally {
      vi.useRealTimers();
    }
    expect(screen.getByText("Export receipt unavailable.")).toBeVisible();
    expect(scrubEvents.size).toBe(0);
    return;
  }
  if (scenario === "delayed") {
    await waitFor(() => expect(piiInvoke).toHaveBeenCalledWith("pii_scrub_receipt", { jobId: "active" }));
    expect(cancel).toBeEnabled();
  }
  completed = true;
  if (scenario === "cancel returned false") fireEvent.click(cancel);
  if (scenario === "event" || scenario === "single leak" || scenario === "delayed") emit("active", "failed");
  if (scenario === "missing" || scenario === "cancel returned false") {
    expect(await within(await screen.findByRole("region", {name:"Scrub receipt"})).findByText("Zero-Leak Verified")).toBeVisible();
  } else {
    expect(await screen.findByText(scenario === "single leak" ? "Failed — 1 leak remaining" : "Failed — 2 leaks remaining")).toBeVisible();
    expect(screen.getByText("Zero-leak verification blocked export because a residual identifier was detected in dataset-000004, column body. No files were written to your output folder.")).toBeVisible();
    expect(screen.queryByText("Zero-Leak Verified")).toBeNull();
  }
  expect(scrubEvents.size).toBe(0);
});

it.each(["resolve", "disconnect"])("protects a manual export during an AI source change (%s)", async scenario => {
  const picker = mockScrubPicker();
  const listing = deferred();
  const receipt = deferred();
  cleanedListInvoke.mockResolvedValue([cleanedBatch]);
  piiInvoke.mockImplementation((command, args) => {
    if (command === "pii_scrub_preview") return Promise.resolve({
      preview_id: "dataset-a", files_scanned: 1, files_skipped: 0, warnings: [],
      entity_counts: {}, detected_columns: [], sample_diffs: [],
    });
    if (command === "pii_scrub_run") return Promise.resolve({ job_id: "manual" });
    if (command === "pii_scrub_receipt") return receipt.promise;
    if (command === "pii_list_sources" && args.paths[0] === "/dataset-b") return listing.promise;
    return picker(command, args);
  });
  await selectScrubSources();
  const scan = screen.getByRole("button", { name: "Scan & Preview" });
  const run = screen.getByRole("button", { name: "Run Clean Export" });
  await waitFor(() => expect(run).toBeEnabled());
  const change = {
    enabled: true, agent_name: "Scout", action_id: "switch",
    action: { kind: "sources", sources: ["/dataset-b"], output_folder: "/output" },
  };
  const emit = (payload: unknown) => act(() => controlEvent.callback!({ payload }));
  emit(change);
  expect(piiInvoke).toHaveBeenCalledWith("pii_list_sources", { paths: ["/dataset-b"] });
  expect(scan).toBeDisabled();
  expect(run).toBeDisabled();
  fireEvent.click(scan);
  fireEvent.click(run);
  expect(piiInvoke.mock.calls.filter(([name]) => name === "pii_scrub_preview")).toHaveLength(1);
  expect(piiInvoke).not.toHaveBeenCalledWith("pii_scrub_run", expect.anything());
  expect(screen.getByRole("button", { name: "Choose Files…" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Remove /canonical/input.csv" })).toBeDisabled();
  if (scenario === "disconnect") {
    emit({ enabled: false });
    expect(run).toBeEnabled();
    fireEvent.click(run);
    await waitFor(() => expect(screen.getByRole("button", { name: "Cancel" })).toBeEnabled());
    emit({ ...change, action_id: "blocked" });
    await waitFor(() => expect(piiInvoke).toHaveBeenCalledWith("ai_control_action_result",
      expect.objectContaining({ actionId: "blocked", error: "busy" })));
    emit({ enabled: false });
    await act(async () => listing.resolve({ files: [], total_files: 1, total_bytes: 100, truncated: false }));
    expect(piiInvoke).not.toHaveBeenCalledWith("pii_scrub_cancel", expect.anything());
    expect(screen.getByText("/canonical/input.csv")).toBeVisible();
    expect(screen.queryByText("/dataset-b")).toBeNull();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeEnabled();
    act(() => scrubEvents.get("pii-scrub-progress")!({
      payload: { job_id: "manual", phase: "done", files_done: 1, files_total: 1, replacements_done: 1 },
    }));
    expect(piiInvoke).toHaveBeenCalledWith("pii_scrub_receipt", { jobId: "manual" });
    await act(async () => receipt.resolve({
      status: "done", zero_leak_readback_passed: true, remaining_leaks_count: 0,
      files_processed: 1, files_skipped: 0, columns_dropped_count: 0,
      tokens_replaced_by_kind: { EMAIL: 1 }, source_manifest_sha256: "dataset-a-manifest",
    }));
    expect(within(await screen.findByRole("region", { name: "Scrub receipt" })).getByText("dataset-a-manifest")).toBeVisible();
    expect(scan).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull();
    return;
  }
  at("Fixed");
  const index = await screen.findByRole("button", { name: "Index cleaned output" });
  expect(index).toBeDisabled();
  fireEvent.click(index);
  expect(invoke).not.toHaveBeenCalledWith("pipeline_index", expect.anything());
  fireEvent.click(screen.getByRole("link", { name: "Prepare Data" }));
  await act(async () => listing.resolve({ files: [], total_files: 1, total_bytes: 100, truncated: false }));
  expect(screen.getByText("/dataset-b")).toBeVisible();
  expect(screen.getByRole("button", { name: "Scan & Preview" })).toBeEnabled();
  expect(screen.getByRole("button", { name: "Run Clean Export" })).toBeDisabled();
  expect(screen.queryByRole("region", { name: "Scrub receipt" })).toBeNull();
  expect(piiInvoke).toHaveBeenCalledWith("ai_control_action_result", expect.objectContaining({
    actionId: "switch",
    snapshot: expect.objectContaining({ selected_sources: ["/dataset-b"], preview_id: null, receipt: undefined }),
  }));
});

it("cancels the active native preview using its start event", async () => {
  const picker = mockScrubPicker();
  const scan = deferred();
  piiInvoke.mockImplementation((command, args) => {
    if (command === "pii_scrub_preview") {
      scrubEvents.get("pii-scrub-preview-started")?.({ payload: { job_id: "scan" } });
      return scan.promise;
    }
    if (command === "pii_scrub_cancel") {
      scan.reject("cancelled");
      return Promise.resolve(true);
    }
    return picker(command, args);
  });
  await selectScrubSources();
  const cancel = await screen.findByRole("button", { name: "Cancel" });
  await waitFor(() => expect(cancel).toBeEnabled());
  fireEvent.click(cancel);
  expect(await screen.findByText("Scan cancelled.")).toBeVisible();
  expect(piiInvoke).toHaveBeenCalledWith("pii_scrub_cancel", { jobId: "scan" });
  expect(scrubEvents.size).toBe(0);
});

const cleanedBatch = {
  id: "export", output_folder: "/exports/verified", source_roots: ["/reports"],
  files_processed: 2, files_skipped: 0, tokens_replaced_by_kind: { EMAIL: 3 },
  completed_at: "2026-01-01", policy_mode: "relational_tokens", exists: true,
  scrub_receipt_sha256: "a", output_manifest_sha256: "c",
};

const cleanedList = {
  files: [{ path: "/exports/verified/book-cleaned.xlsx", relative_path: "book-cleaned.xlsx",
    name: "book-cleaned.xlsx", kind: "xlsx", size_bytes: 123 }],
  total_files: 1, total_bytes: 123, truncated: false,
};

const catalogRun = {
  run_id: "export", actor: "ai:Analyst", output_dir: cleanedBatch.output_folder,
  completed_at: cleanedBatch.completed_at, policy_mode: "relational_tokens", discovery_scope: "filtered",
  status: "completed", verification_scope: "passed_with_exclusions", kept_columns_count: 2,
  cleaned_count: 1, skipped_count: 1, failed_count: 0,
};
const catalogFile = {
  ...catalogRun, id: 8, source_path: "/reports/book.xlsx", source_sha256: "a".repeat(64),
  output_path: cleanedList.files[0].path, output_sha256: "b".repeat(64), outcome: "cleaned",
  disk_state: "present", metadata_stripped: true, dropped_columns_count: 3, entity_counts_json: { EMAIL: 4, PERSON: 2 },
  kept_columns_coords_json: [{ sheet: 2, column: 0, output_index: 1 }, { sheet: 2, column: 4, output_index: 2 }],
};
const sweepCounts = { present: 2, possibly_changed: 1, missing: 1, unavailable: 1 };

function openCatalog() {
  render(<App />);
  at("Fixed");
  return within(screen.getByRole("region", { name: "File and process catalog" }));
}

it("pages and searches both catalog lists and supports keyboard navigation to attention items", async () => {
  const runs = Array.from({ length: 51 }, (_, i) => ({ ...catalogRun, run_id: String(i), output_dir: "/out/run-" + i }));
  const files = runs.map((run, i) => ({ ...catalogFile, id: i, source_path: run.output_dir + ".csv" }));
  invoke.mockImplementation(async (command, args) => {
    if (command === "catalog_sweep") return sweepCounts;
    if (command === "catalog_runs") return runs.filter(run => run.output_dir.includes(args.search)).slice(args.offset, args.offset + args.limit);
    if (command === "catalog_files") {
      if (args.filter === "needs_attention") return [{ ...catalogFile, outcome: "skipped", reason_code: "unsupported_format" }];
      return files.filter(file => file.source_path.includes(args.search)).slice(args.offset, args.offset + args.limit);
    }
  });
  const catalog = openCatalog();
  const tab = catalog.getByRole("tab", { name: "Runs" });
  expect(tab).toHaveAttribute("aria-selected", "true");
  expect(await catalog.findByText(/Last checked/)).toBeVisible();
  expect(catalog.getByText("Possibly changed 1")).toBeVisible();
  expect(await catalog.findAllByRole("listitem")).toHaveLength(50);
  fireEvent.click(catalog.getByRole("button", { name: "Next runs" }));
  expect(await catalog.findByText("run-50")).toBeVisible();
  fireEvent.change(catalog.getByRole("searchbox"), { target: { value: "run-20" } });
  expect(await catalog.findByText("run-20")).toBeVisible();
  expect(catalog.queryByText("run-50")).toBeNull();
  fireEvent.keyDown(tab, { key: "ArrowRight" });
  const filesTab = catalog.getByRole("tab", { name: "Files" });
  expect(filesTab).toHaveFocus();
  expect(await catalog.findAllByRole("button", { name: /run-.*csv/ })).toHaveLength(50);
  fireEvent.click(catalog.getByRole("button", { name: "Next files" }));
  expect(await catalog.findByText("run-50.csv")).toBeVisible();
  fireEvent.change(catalog.getByRole("searchbox"), { target: { value: "run-10" } });
  expect(await catalog.findByText("run-10.csv")).toBeVisible();
  fireEvent.click(catalog.getByRole("button", { name: "Cleaned" }));
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("catalog_files", expect.objectContaining({ filter: "cleaned", offset: 0, search: "run-10" })));
  fireEvent.keyDown(filesTab, { key: "End" });
  expect(catalog.getByRole("tab", { name: "Needs attention 1" })).toHaveFocus();
  expect(await catalog.findByText(/Unsupported file format/)).toBeVisible();
  expect(catalog.getByRole("tabpanel", { name: /Needs attention/ })).toBeVisible();
  fireEvent.keyDown(document.activeElement!, { key: "Home" });
  expect(tab).toHaveFocus();
});

it("filters by run, clears the filter and distinguishes verification and disk states", async () => {
  const other = { ...catalogFile, id: 9, run_id: "other", source_path: "/other.csv", kept_columns_count: 0,
    verification_scope: "readback_passed", disk_state: "missing" };
  invoke.mockImplementation(async (command, args) => {
    if (command === "catalog_runs") return [catalogRun];
    if (command === "catalog_sweep") return sweepCounts;
    if (command === "catalog_files") return args.runId ? [catalogFile] : [
      catalogFile, other, { ...other, id: 10, disk_state: "unavailable" },
      { ...other, id: 11, disk_state: "modified_since_verification" },
      { ...other, id: 12, disk_state: undefined, verification_scope: "review_required" },
      { ...other, id: 13, disk_state: undefined, verification_scope: "unchecked" },
    ];
  });
  const catalog = openCatalog();
  expect(await catalog.findByText(/AI: Analyst/)).toHaveTextContent("Relational tokens");
  fireEvent.click(catalog.getByRole("button", { name: "View files" }));
  expect(await catalog.findByText("book.xlsx")).toBeVisible();
  expect(invoke).toHaveBeenCalledWith("catalog_files", expect.objectContaining({ runId: "export", filter: "all" }));
  expect(catalog.queryByText("other.csv")).toBeNull();
  fireEvent.click(catalog.getByRole("button", { name: "Clear filter" }));
  expect(await catalog.findAllByText("Readback passed")).toHaveLength(2);
  expect(catalog.getByText("Passed with exclusions (2 kept columns)")).toHaveClass("warning");
  expect(catalog.getByText("Modified since verification")).toHaveClass("danger");
  expect(catalog.getByText("Review required")).toHaveClass("danger");
  expect(catalog.getByText("Unchecked")).toHaveClass("neutral");
  expect(catalog.getByText("Missing")).toHaveClass("danger");
  expect(catalog.getByText("Unavailable")).toHaveClass("neutral");
  expect(catalog.queryByText("Zero-Leak Verified")).toBeNull();
});

it("shows conflicting relational namespaces and changed hashes in the run and its tracked output", async () => {
  cleanedListInvoke.mockResolvedValue([cleanedBatch]);
  invoke.mockImplementation(async command => {
    if (command === "catalog_runs") return [catalogRun];
    if (command === "catalog_files") return [catalogFile];
    if (command === "catalog_sweep") return sweepCounts;
    if (command === "catalog_verify_folder") return {
      verified: false, mixed_relational_runs: true, run_ids: ["export", "second"],
      files: [{ path: catalogFile.output_path, disk_state: "modified_since_verification" }],
      verification_scope: "review_required", kept_columns_count: 2,
    };
  });
  const catalog = openCatalog();
  fireEvent.click(await catalog.findByRole("button", { name: "Verify folder" }));
  expect(invoke).toHaveBeenCalledWith("catalog_verify_folder", { outputFolder: catalogRun.output_dir });
  const warning = await catalog.findByText(/cannot be safely joined/);
  expect(warning).toHaveClass("warning");
  expect(warning).toHaveTextContent("export, second");
  expect(warning).toHaveTextContent("[PERSON_001]");
  expect(catalog.getByRole("button", { name: "Index output" })).toBeEnabled();
  expect(within(screen.getByRole("region", { name: "Cleaned outputs" })).getByText("Modified since verification")).toBeVisible();
  fireEvent.click(catalog.getByRole("button", { name: "View files" }));
  expect(await catalog.findByText("Modified since verification")).toBeVisible();
  fireEvent.click(screen.getByRole("link", { name: "Prepare Data" }));
  expect(screen.getByText("Modified since verification")).toBeVisible();
});

it("keeps the newest sweep when checks finish out of order and preserves legacy outputs", async () => {
  const first = deferred();
  cleanedListInvoke.mockResolvedValue([cleanedBatch]);
  let checks = 0;
  invoke.mockImplementation(async command => {
    if (command === "catalog_sweep") return checks++ ? sweepCounts : first.promise;
    if (command === "catalog_runs" || command === "catalog_files") return [];
  });
  const catalog = openCatalog();
  expect(await catalog.findByText(/cannot be reconstructed automatically/)).toBeVisible();
  expect(await screen.findByText("Cleaned from reports")).toBeVisible();
  fireEvent.click(catalog.getByRole("button", { name: "Check files" }));
  expect(await catalog.findByText("Present 2")).toBeVisible();
  await act(async () => first.resolve({ ...sweepCounts, present: 999 }));
  expect(catalog.getByText("Present 2")).toBeVisible();
});

it("inspects history, previews tracked files and writes attributed, append-only annotations", async () => {
  cleanedListInvoke.mockResolvedValue([cleanedBatch]);
  const target = { target_kind: "file", target_key: catalogFile.source_sha256, author: "user", created_at: "2026-01-01" };
  const notes = [{ ...target, id: 1, body: "Agent review", author: "ai:Analyst", supersedes_id: null }];
  let tags: (typeof target & { tag: string })[] = [];
  invoke.mockImplementation(async (command, args) => {
    if (command === "catalog_sweep") return sweepCounts;
    if (command === "catalog_runs") return [catalogRun];
    if (command === "catalog_files") return [catalogFile];
    if (command === "catalog_file_history") return {
      files: [{ ...catalogFile, id: 6, run_id: "first", actor: "user", completed_at: "2025-01-01" }, catalogFile],
      tags, notes: [...notes],
    };
    if (command === "catalog_add_note") {
      notes.push({ ...target, id: notes.length + 1, body: args.body, supersedes_id: args.supersedesId ?? null });
      return notes.length;
    }
    if (command === "catalog_set_tag") tags = args.remove ? [] : [{ ...target, tag: args.tag }];
    if (command === "clean_file_preview") return { kind: "text", text: "Cleaned text", truncated: false };
  });
  const catalog = openCatalog();
  fireEvent.click(await catalog.findByRole("tab", { name: /Needs attention/ }));
  fireEvent.click(await catalog.findByText("book-cleaned.xlsx"));
  const inspector = within(screen.getByRole("dialog", { name: "File timeline and notes" }));
  expect(invoke).toHaveBeenCalledWith("catalog_file_history", { key: "8" });
  expect(inspector.getByText("Original input (may contain personal data)")).toBeVisible();
  expect(inspector.getByText("SHA-256 " + catalogFile.source_sha256)).toBeVisible();
  expect(inspector.getByText("SHA-256 " + catalogFile.output_sha256)).toBeVisible();
  expect(await inspector.findByText("Discovery scope · Filtered")).toBeVisible();
  expect(inspector.getAllByRole("listitem")[0]).toHaveTextContent("Run first");
  expect(inspector.getAllByRole("listitem")[1]).toHaveTextContent("Run export");
  expect(inspector.getAllByRole("listitem")[1]).toHaveTextContent("EMAIL 4 · PERSON 2");
  expect(inspector.getAllByRole("listitem")[1]).toHaveTextContent("3 dropped · 2 kept · Metadata stripped Yes");
  expect(inspector.getAllByText("Sheet 2 · Input column 1 → output column 2")).toHaveLength(2);
  expect(inspector.getByText("Notes stay local on this Mac and are never included in buyer packages. An authorized local AI assistant can read them while connected.")).toBeVisible();
  expect(inspector.getByText("Agent review").closest("article")).toHaveTextContent("AI: Analyst");
  expect(inspector.queryByText("Edit / Supersede")).toBeNull();
  fireEvent.change(inspector.getByLabelText("New tag"), { target: { value: "reviewed" } });
  fireEvent.click(inspector.getByText("Add tag"));
  fireEvent.click(await inspector.findByRole("button", { name: "Remove tag reviewed" }));
  await waitFor(() => expect(inspector.queryByText("reviewed")).toBeNull());
  expect(invoke).toHaveBeenCalledWith("catalog_set_tag", { targetKind: "file", targetKey: target.target_key, tag: "reviewed", remove: true });
  fireEvent.change(inspector.getByLabelText("Add note"), { target: { value: "First note" } });
  fireEvent.click(inspector.getByText("Save note"));
  expect((await inspector.findByText("First note", { selector: "p" })).closest("article")).toHaveTextContent("You");
  fireEvent.click(inspector.getByText("Edit / Supersede"));
  fireEvent.change(inspector.getByLabelText("Superseding note"), { target: { value: "Revised note" } });
  fireEvent.click(inspector.getByText("Save superseding note"));
  expect(await inspector.findByText("Revised note", { selector: "p" })).toBeVisible();
  expect(inspector.getByText("First note").closest("article")).toHaveTextContent("Superseded");
  expect(invoke).toHaveBeenCalledWith("catalog_add_note", { targetKind: "file", targetKey: target.target_key, body: "Revised note", supersedesId: 2 });
  fireEvent.click(inspector.getByText("Reveal in Finder"));
  expect(invoke).toHaveBeenCalledWith("reveal_in_finder", { batchId: "export" });
  fireEvent.click(inspector.getByText("Preview cleaned file"));
  expect(await screen.findByText("Cleaned text")).toBeVisible();
  expect(invoke).toHaveBeenCalledWith("clean_file_preview", expect.objectContaining({ batchId: "export", relativePath: "book-cleaned.xlsx" }));
});

it.each([false, true])("discloses kept columns and opens Manage Data from the receipt (catalog warning: %s)", async warning => {
  const picker = mockScrubPicker();
  piiInvoke.mockImplementation(async (command, args) => {
    if (command === "pii_scrub_preview") return {
      preview_id: "preview", files_scanned: 1, files_skipped: 0, warnings: [],
      entity_counts: {}, detected_columns: [], sample_diffs: [],
    };
    if (command === "pii_scrub_run") return { job_id: "export" };
    if (command === "pii_scrub_receipt") return {
      status: "done", zero_leak_readback_passed: true, remaining_leaks_count: 0,
      files_processed: 1, files_skipped: 0, columns_dropped_count: 0, office_metadata_stripped: false,
      tokens_replaced_by_kind: {}, kept_columns_count: 2, verification_scope: "passed_with_exclusions",
      catalog_warning: warning ? "Could not save export history." : undefined,
    };
    return picker(command, args);
  });
  invoke.mockImplementation(async command => {
    if (command === "catalog_files") return [catalogFile];
    if (command === "catalog_runs") return [catalogRun];
    return sweepCounts;
  });
  await selectScrubSources();
  const run = screen.getByRole("button", { name: "Run Clean Export" });
  await waitFor(() => expect(run).toBeEnabled());
  fireEvent.click(run);
  expect(await screen.findByText("Passed with exclusions (2 kept columns)")).toHaveClass("warning");
  expect(screen.queryByText("Zero-Leak Verified")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "View results in Manage Data →" }));
  if (warning) {
    expect(await screen.findByText(/AI: Analyst/)).toBeVisible();
    expect(screen.getByRole("tab", { name: "Runs" })).toHaveAttribute("aria-selected", "true");
    return;
  }
  expect(await screen.findByText("book.xlsx")).toBeVisible();
  expect(screen.getByRole("tab", { name: "Fixed" })).toHaveAttribute("aria-selected", "true");
  expect(screen.getByRole("tab", { name: "Files" })).toHaveAttribute("aria-selected", "true");
  expect(invoke).toHaveBeenCalledWith("catalog_files", expect.objectContaining({ runId: "export" }));
});

it("opens the latest cleaned output from Prepare Data and expands its files in Manage Data", async () => {
  cleanedListInvoke.mockResolvedValue([cleanedBatch, {
    ...cleanedBatch, id: "older", output_folder: "/exports/old", exists: false,
  }]);
  piiInvoke.mockResolvedValue(cleanedList);
  render(<App />);
  const latest = await screen.findByRole("button", { name: /Cleaned output verified · 2 files Zero-Leak Verified/ });
  fireEvent.click(latest);
  expect(await screen.findByRole("button", { name: "book-cleaned.xlsx" })).toBeVisible();
  expect(screen.getByText("Folder missing")).toBeVisible();
  expect(document.activeElement).toHaveTextContent("verified");
});

it("inspects and indexes a verified folder independently of raw file filters, then removes its entry", async () => {
  mockSourceList();
  const raw = piiInvoke.getMockImplementation()!;
  piiInvoke.mockImplementation(async (command, args) => {
    if (command === "pii_list_sources" && args.paths[0] === cleanedBatch.output_folder) return cleanedList;
    return raw(command, args);
  });
  cleanedListInvoke.mockResolvedValue([cleanedBatch]);
  invoke.mockImplementation(async command => {
    if (command === "cleaned_outputs_remove") cleanedListInvoke.mockResolvedValue([]);
    if (command === "clean_file_preview") return {
      kind: "table", sheets: ["First", "Second"], columns: ["Contact"], rows: [["[EMAIL_001]"]], total_rows: 201,
    };
    if (command === "pipeline_index") {
      modelsInvoke.mockResolvedValue({ ...readyModels, last_indexed_folder: cleanedBatch.output_folder + "/" });
      return { failed: 0, completed: 2, total: 2, skipped: 0 };
    }
  });
  render(<App />);
  at("Raw");
  expect(screen.getByRole("heading", { name: "Input sources" })).toBeVisible();
  at("Published");
  expect(screen.getByRole("heading", { name: "Indexed library" })).toBeVisible();
  at("Fixed");
  const outputs = within(screen.getByRole("region", { name: "Cleaned outputs" }));
  expect(await outputs.findByText("Cleaned from reports")).toBeVisible();
  at("Raw");
  fireEvent.click(screen.getByRole("button", { name: "Choose Folder…" }));
  fireEvent.click(await screen.findByRole("checkbox", { name: "one.csv" }));
  expect(screen.getByText(/Indexing here uses your selected inputs/)).toBeVisible();
  at("Fixed");
  const fixed = within(screen.getByRole("region", { name: "Cleaned outputs" }));
  fireEvent.click(fixed.getByRole("button", { name: "View cleaned files" }));
  fireEvent.click(await fixed.findByRole("button", { name: "book-cleaned.xlsx" }));
  const dialog = within(await screen.findByRole("dialog", { name: "File Preview" }));
  expect(await dialog.findByText("[EMAIL_001]")).toBeVisible();
  fireEvent.click(dialog.getByRole("tab", { name: "Second" }));
  fireEvent.click(await dialog.findByRole("button", { name: "Next rows" }));
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("clean_file_preview", {
    batchId: "export", relativePath: "book-cleaned.xlsx", sheet: 1, offset: 200, limit: 50000,
  }));
  fireEvent.click(dialog.getByRole("button", { name: "Close" }));
  fireEvent.click(fixed.getByRole("button", { name: "Reveal in Finder" }));
  expect(invoke).toHaveBeenCalledWith("reveal_in_finder", { batchId: "export" });
  fireEvent.click(fixed.getByRole("button", { name: "Index cleaned output" }));
  expect(invoke).toHaveBeenCalledWith("pipeline_index", {
    folder: cleanedBatch.output_folder, progress: expect.anything(), includeFiles: undefined, excludeFiles: undefined,
  });
  at("Fixed");
  expect(await screen.findByText("Indexed & Ready")).toBeVisible();
  expect(screen.queryByText(/Indexing here uses your selected inputs/)).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Remove from list" }));
  expect(invoke).toHaveBeenCalledWith("cleaned_outputs_remove", { id: "export" });
  expect(await screen.findByRole("button", { name: "Clean data" })).toBeVisible();
});

it("downloads the search model and opens buyer review only after indexing the cleaned output", async () => {
  modelsInvoke.mockResolvedValue(missingModels);
  cleanedListInvoke.mockResolvedValue([cleanedBatch]);
  invoke.mockImplementation(async command => {
    if (command === "listing_status") return { listing_authority_preview_v1: true, code: "REVIEW_REQUIRED" };
    if (command === "pipeline_index") {
      modelsInvoke.mockResolvedValue({ ...readyModels, last_indexed_folder: cleanedBatch.output_folder });
      return { failed: 0, completed: 2, total: 2, skipped: 0 };
    }
  });
  render(<App />);
  at("Fixed");
  expect(await screen.findByRole("button", { name: "Download search model & index cleaned output" })).toBeEnabled();
  modelsInvoke.mockResolvedValue(readyModels);
  fireEvent.click(await screen.findByRole("button", { name: "Index & prepare for Market →" }));
  expect(await screen.findByRole("region", { name: "Published Data" })).toBeVisible();
  expect(modelsInvoke).toHaveBeenCalledWith("models_download", expect.anything());
  expect(invoke).toHaveBeenCalledWith("pipeline_index", expect.objectContaining({ folder: cleanedBatch.output_folder }));
  expect(await screen.findByRole("region", { name: "What your buyer receives" })).toBeVisible();
  at("Fixed");
  fireEvent.click(await screen.findByRole("button", { name: "Prepare for ai.market →" }));
  expect(screen.getByRole("region", { name: "Published Data" })).toBeVisible();
  expect(invoke.mock.calls.filter(([name]) => name === "pipeline_index")).toHaveLength(1);
});

it("filters samples, requires a fresh policy and copies only the receipt even for an instant export", async () => {
  const user = userEvent.setup();
  const picker = mockScrubPicker();
  const receipt = {
    status: "done", zero_leak_readback_passed: true, remaining_leaks_count: 0,
    files_processed: 1, files_skipped: 0, columns_dropped_count: 1, office_metadata_stripped: false,
    tokens_replaced_by_kind: { EMAIL: 1 }, error: null, engine_version: "1", completed_at: "2026-01-01",
    policy_mode: "relational_tokens", scrub_receipt_sha256: "a", source_manifest_sha256: "b", output_manifest_sha256: "c",
  };
  const policy = {
    mode: "relational_tokens", strip_office_metadata: true, neutralize_filenames: false,
    locale: null, blocklist_terms: ["maria", "wh2", "supplier.example"], allowlist_terms: ["Melissa"],
    column_actions: { "file:1": "drop" },
  };
  piiInvoke.mockImplementation(async (command, args) => {
    if (command === "pii_scrub_preview") return {
      preview_id: args.policy.column_actions["file:1"] ? "fresh" : "old",
      files_scanned: 1, files_skipped: 0, warnings: [], entity_counts: { EMAIL: 1, TERM: 1 },
      detected_columns: [
        { name: "Contact", column_key: "file:1", file_kind: "csv", entity_counts: { EMAIL: 1 }, action: "replace" },
        { name: "", column_key: "file:2", file_kind: "csv", entity_counts: {}, action: "replace" },
      ],
      sample_diffs: [
        { column_key: "file:1", file_label: "file", location: "A1", entity_kind: "EMAIL", before: "a@example.org", after: "[EMAIL_001]" },
        { column_key: null, file_label: "file", location: "B1", entity_kind: "TERM", before: "maria", after: "[TERM_001]" },
      ],
    };
    if (command === "pii_scrub_run") {
      scrubEvents.get("pii-scrub-progress")?.({ payload: {
        job_id: "export", phase: "done", files_done: 1, files_total: 1, replacements_done: 1,
      } });
      return { job_id: "export" };
    }
    if (command === "pii_scrub_receipt") return { ...receipt, blocklist_terms: ["maria"], before: "a@example.org" };
    return picker(command, args);
  });
  cleanedListInvoke.mockResolvedValueOnce([]).mockResolvedValue([cleanedBatch]);
  await selectScrubSources();
  const run = await screen.findByRole("button", { name: "Run Clean Export" });
  fireEvent.click(await screen.findByRole("button", { name: "Contact" }));
  expect(screen.getByRole("combobox", { name: "Action for column (file:2)" })).toBeVisible();
  expect(screen.queryByText("maria")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Show all" }));
  expect(screen.getByText("maria")).toBeVisible();
  fireEvent.change(screen.getByRole("combobox", { name: /Action for Contact/ }), { target: { value: "drop" } });
  fireEvent.change(screen.getByRole("textbox", { name: /Corporate Blocklist/ }), { target: { value: "maria, wh2\nsupplier.example" } });
  fireEvent.change(screen.getByRole("textbox", { name: /Protected Allowlist/ }), { target: { value: "Melissa" } });
  expect(run).toBeDisabled();
  fireEvent.click(screen.getByRole("button", { name: "Refresh preview" }));
  await waitFor(() => expect(run).toBeEnabled());
  expect(piiInvoke).toHaveBeenCalledWith("pii_scrub_preview", {
    sourceRoots: ["/canonical/input.csv"], outputDir: "/output", policy,
  });
  fireEvent.click(run);
  expect(await within(await screen.findByRole("region", {name:"Scrub receipt"})).findByText("Zero-Leak Verified")).toBeVisible();
  expect(piiInvoke).toHaveBeenCalledWith("pii_scrub_run", { previewId: "fresh", policy });
  expect(piiInvoke).toHaveBeenCalledWith("pii_scrub_receipt", { jobId: "export" });
  await user.click(screen.getByRole("button", { name: "Copy Receipt JSON" }));
  expect(JSON.parse(await navigator.clipboard.readText())).toEqual(receipt);
  expect(run).toBeDisabled();
  expect(cleanedListInvoke).toHaveBeenCalledTimes(2);
  expect(await screen.findByRole("button", { name: "Index cleaned files →" })).toBeEnabled();
  fireEvent.click(screen.getByRole("button", { name: "Reveal in Finder" }));
  expect(invoke).toHaveBeenCalledWith("reveal_in_finder", { batchId: "export" });
  piiInvoke.mockResolvedValue(cleanedList);
  fireEvent.click(screen.getByRole("button", { name: "View cleaned files in Manage Data →" }));
  expect(await screen.findByRole("button", { name: "book-cleaned.xlsx" })).toBeVisible();
});

it("pages through indexed files and previews sheets, rows, truncated text and unavailable files", async () => {
  modelsInvoke.mockResolvedValue({ ...readyModels, last_indexed_folder: "/docs" });
  invoke.mockImplementation(async (command, args) => {
    if (command === "library_files") return {
      total: 51, files: (args.offset ? ["notes.txt"] : ["book.xlsx", "missing.pdf"]).map(name => ({
        name, file_id: name, folder: "/docs", kind: name.split(".")[1], size_bytes: 123,
        passages: 2, indexed_at: null, status: "indexed",
      })),
    };
    if (command === "file_preview") {
      if (args.fileId === "missing.pdf") return { kind: "none", reason: "indexed_file_changed" };
      if (args.fileId === "notes.txt") return { kind: "text", text: "<b>literal</b>", truncated: true };
      return { kind: "table", sheets: ["First", "Second"], columns: ["Entry"], rows: [[args.sheet ?? "First", args.offset]], total_rows: 201 };
    }
    return { available: false };
  });
  render(<App />);
  at("Published");
  fireEvent.click(await screen.findByRole("button", { name: "book.xlsx" }));
  const dialog = within(screen.getByRole("dialog", { name: "File Preview" }));
  const first = await dialog.findByRole("tab", { name: "First" });
  const second = dialog.getByRole("tab", { name: "Second" });
  fireEvent.keyDown(first, { key: "ArrowRight" });
  expect(second).toHaveFocus();
  expect(dialog.getByRole("tabpanel", { name: "Second" })).toHaveAttribute("id", second.getAttribute("aria-controls"));
  fireEvent.keyDown(second, { key: "Home" });
  expect(first).toHaveFocus();
  fireEvent.keyDown(first, { key: "End" });
  fireEvent.click(await dialog.findByRole("button", { name: "Next rows" }));
  expect(await dialog.findByText("200")).toBeVisible();
  expect(invoke).toHaveBeenCalledWith("file_preview", { fileId: "book.xlsx", sheet: "Second", offset: 200, limit: 50000 });
  fireEvent.click(dialog.getByRole("button", { name: "Close" }));
  fireEvent.click(screen.getByRole("button", { name: "missing.pdf" }));
  expect(await screen.findByText("indexed file changed")).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "Close" }));
  fireEvent.click(screen.getByRole("button", { name: "Next files" }));
  fireEvent.click(await screen.findByRole("button", { name: "notes.txt" }));
  expect(await screen.findByText("Preview truncated")).toBeVisible();
  expect(screen.getByText("<b>literal</b>")).toBeVisible();
  expect(invoke).toHaveBeenCalledWith("library_files", { offset: 50, limit: 50 });
});
async function aiAction(id: string, action: object) {
  const connected = { enabled: true, agent_name: "Scout" };
  act(() => controlEvent.callback!({ payload: { ...connected, action_id: id, action } }));
  await waitFor(() => expect(piiInvoke).toHaveBeenCalledWith("ai_control_action_result",
    expect.objectContaining({ actionId: id, error: undefined })));
  act(() => controlEvent.callback!({ payload: connected }));
}

it("switches data and settings tabs through AI navigation and syncs readiness", async () => {
  modelsInvoke.mockResolvedValue({ ...readyModels, search: { verified: true, pin: missingModels.files[0] }, answer: { state: "ready", pin: missingModels.files[0] }, needs_reindex: true });
  mockListing();
  render(<App />);
  await waitFor(() => expect(controlEvent.callback).toBeDefined());
  for (const tab of ["Raw", "Fixed", "Published"]) {
    await aiAction(tab, { kind: "navigate", view: "Manage Data", tab });
    expect(screen.getByRole("tab", { name: tab })).toHaveAttribute("aria-selected", "true");
  }
  for (const tab of ["Prerequisites & Connections", "General & About", "Install Models"]) {
    await aiAction(tab, { kind: "navigate", view: "Settings", tab });
    expect(screen.getByRole("tab", { name: tab })).toHaveAttribute("aria-selected", "true");
  }
  await waitFor(() => expect(piiInvoke).toHaveBeenCalledWith("ai_control_sync_state", {
    snapshot: expect.objectContaining({
      data_tab: "Published", settings_tab: "Install Models",
      publish: { listing_preview: true, estate_preview: false, reason: "Review required", draft: null },
      models: { ready: true, downloading: false, answer_ready: true, search_model_verified: true, answer_state: "ready", needs_reindex: true },
    }),
  }));
});

const localDraft = { title: "Quarterly reports", brief: "Summary", description: "Clean data", category: "Finance", tags: "2026" };

it("reports a rejected verified AI search with its native error and a friendly message", async () => {
  modelsInvoke.mockResolvedValue({ ...readyModels, last_indexed_folder: "/clean" });
  invoke.mockImplementation(async command => {
    if (command === "pipeline_search") throw "unverified_index";
    return { available: false };
  });
  render(<App />);
  await waitFor(() => expect(controlEvent.callback).toBeDefined());
  act(() => controlEvent.callback!({ payload: {
    enabled: true, agent_name: "Scout", action_id: "stale",
    action: { kind: "search", query: "reports", indexed_folder: "/clean" },
  } }));
  expect(await screen.findByText("Index a verified clean export (without kept columns or allowlist exemptions) before searching from your AI.")).toBeVisible();
  expect(invoke).toHaveBeenCalledWith("pipeline_search", { query: "reports", expectedIndexedFolder: "/clean" });
  await waitFor(() => expect(piiInvoke).toHaveBeenCalledWith("ai_control_action_result",
    expect.objectContaining({ actionId: "stale", error: "unverified_index" })));
});

it("clears the AI draft when the indexed folder changes", async () => {
  modelsInvoke.mockResolvedValue({ ...readyModels, last_indexed_folder: "/first" });
  render(<App />);
  await waitFor(() => expect(controlEvent.callback).toBeDefined());
  await aiAction("draft", { kind: "publish_draft", draft: localDraft });
  expect(screen.getByRole("region", { name: "Local listing draft" })).toBeVisible();
  modelsInvoke.mockResolvedValue({ ...readyModels, last_indexed_folder: "/second" });
  await act(async () => { modelEvents.callback?.(); });
  expect(screen.queryByRole("region", { name: "Local listing draft" })).toBeNull();
  await waitFor(() => expect(piiInvoke).toHaveBeenCalledWith("ai_control_sync_state", {
    snapshot: expect.objectContaining({
      library: expect.objectContaining({ indexed_folder: "/second" }),
      publish: expect.objectContaining({ draft: null }),
    }),
  }));
});

it("shows an AI draft locally even when listing preview is disabled", async () => {
  render(<App />);
  await waitFor(() => expect(controlEvent.callback).toBeDefined());
  await aiAction("draft", { kind: "publish_draft", draft: localDraft });
  const summary = within(screen.getByRole("region", { name: "Local listing draft" }));
  for (const value of Object.values(localDraft)) expect(summary.getByText(value)).toBeVisible();
  expect(summary.getByText(/click to submit/)).toBeVisible();
  expect(screen.queryByRole("button", { name: "Review what your buyer receives" })).toBeNull();
  expect(invoke.mock.calls.some(([name]) => name === "get_listing_handoff" || name === "listing_review")).toBe(false);
  expect(piiInvoke).toHaveBeenCalledWith("ai_control_action_result", expect.objectContaining({
    snapshot: expect.objectContaining({ view: "Published Data", publish: expect.objectContaining({ draft: localDraft }) }),
  }));
});

it("prefills an accepted listing and resets the handoff and attestation on AI changes", async () => {
  mockListing();
  const original = invoke.getMockImplementation()!;
  invoke.mockImplementation((command, args) => command === "get_listing_handoff" ? { handoff: "old-handoff" } : original(command, args));
  const review = within(await openListing());
  fireEvent.click(await review.findByRole("checkbox", { name: /Include unsupported.pdf/ }));
  fireEvent.click(review.getByRole("button", { name: "Rebuild purchaser preview" }));
  const accept = await review.findByRole("button", { name: "Accept this exact generation" });
  fireEvent.click(review.getByRole("checkbox", { name: /I reviewed/ }));
  fireEvent.click(accept);
  await review.findByRole("region", { name: "ai.market draft" });
  await aiAction("prefill", { kind: "publish_draft", draft: localDraft });
  const draft = within(review.getByRole("region", { name: "ai.market draft" }));
  for (const [field, value] of Object.entries(localDraft)) {
    expect(draft.getByLabelText(new RegExp(field, "i"))).toHaveValue(value);
  }
  expect(draft.getByRole("checkbox", { name: /rights/ })).not.toBeChecked();
  expect(invoke.mock.calls.some(([name]) => name === "get_listing_handoff")).toBe(false);
  fireEvent.click(draft.getByRole("checkbox", { name: /rights/ }));
  fireEvent.click(draft.getByRole("button", { name: "Prepare listing handoff" }));
  expect(await draft.findByDisplayValue("old-handoff")).toBeVisible();
  await aiAction("update", { kind: "publish_draft", draft: { ...localDraft, title: "Revised" } });
  const updated = within(review.getByRole("region", { name: "ai.market draft" }));
  expect(updated.getByLabelText("Title")).toHaveValue("Revised");
  expect(updated.queryByDisplayValue("old-handoff")).toBeNull();
  expect(updated.getByRole("checkbox", { name: /rights/ })).not.toBeChecked();
  expect(invoke.mock.calls.filter(([name]) => name === "get_listing_handoff")).toHaveLength(1);
});

it("authorizes local control, applies live actions and revokes access from the top bar", async () => {
  mockSourceList();
  const picker = piiInvoke.getMockImplementation()!;
  const connected = { enabled: true, agent_name: "Scout", pending_request: null };
  const emit = (payload: unknown) => act(() => controlEvent.callback!({ payload }));
  const request = { request_id: "r1", agent_name: "Scout", summary: "Preview reports" };
  const prompt = "Read ~/.vectoraiz/WORK_WITH_MY_AI.md and connect to ~/.vectoraiz/control.sock to help me configure and run vectorAIz.";
  const user = userEvent.setup();
  invoke.mockImplementation(async (command) => {
    if (command === "pipeline_index") return { completed: 2, skipped: 0, failed: 0, total: 2 };
    if (command === "pipeline_search") return {
      hits: [{ chunk: { chunk_id: "c", doc_id: "doc", page: 1, text: "Library search result" }, score: 1 }],
      unavailable: [],
    };
    return { available: false };
  });
  piiInvoke.mockImplementation(async (command, args) => {
    if (command === "ai_control_start") return { prompt, state: { enabled: true }, guide_markdown: "Guide" };
    if (command === "ai_control_respond") emit(args.allow ? connected : { enabled: true });
    if (command === "ai_control_disconnect") emit({ enabled: false });
    if (command === "pii_scrub_preview") return {
      preview_id: "preview", files_scanned: 2, files_skipped: 0, entity_counts: { EMAIL: 1 },
      detected_columns: [], warnings: [],
      sample_diffs: [{ before: "private@example.invalid", after: "[EMAIL]", entity_kind: "EMAIL" }],
    };
    if (command === "pii_scrub_run") return { job_id: "export" };
    if (command === "pii_scrub_receipt") return {
      status: "done", zero_leak_readback_passed: true, remaining_leaks_count: 0,
      files_processed: 2, files_skipped: 0, columns_dropped_count: 0, office_metadata_stripped: true,
      tokens_replaced_by_kind: { EMAIL: 1 }, error: null, engine_version: "1", completed_at: "2026-01-01",
      policy_mode: "category_tags", scrub_receipt_sha256: "a", source_manifest_sha256: "b", output_manifest_sha256: "c",
      blocklist_terms: ["hidden-term"], before: "private@example.invalid",
    };
    return picker(command, args);
  });
  render(<App />);
  await user.click(screen.getByRole("link", { name: "Prepare Data" }));
  await user.click(screen.getByRole("button", { name: "Work with my AI" }));
  await user.click(screen.getByRole("button", { name: "Copy one line" }));
  expect(await screen.findByText(prompt)).toBeVisible();
  expect(await navigator.clipboard.readText()).toBe(prompt);
  emit({ enabled: true, pending_request: request });
  expect(screen.getByText("Do you allow your AI to control vectorAIz?")).toBeVisible();
  expect(screen.getByText(/Preview reports/)).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Deny" }));
  expect(piiInvoke).toHaveBeenCalledWith("ai_control_respond", { requestId: "r1", allow: false });
  emit({ enabled: true, pending_request: { ...request, request_id: "r2" } });
  await user.click(screen.getByRole("button", { name: "Allow AI Control" }));
  expect(piiInvoke).toHaveBeenCalledWith("ai_control_respond", { requestId: "r2", allow: true });
  const disconnect = screen.getByRole("button", { name: "Controlled by Scout · Disconnect" });
  async function action(id: string, value: object) {
    emit({ ...connected, action_id: id, action: value, explanation: "Preparing reports" });
    await waitFor(() => expect(piiInvoke).toHaveBeenCalledWith("ai_control_action_result", expect.objectContaining({ actionId: id })));
    emit({ ...connected, explanation: "Preparing reports" });
  }
  await action("1", { kind: "navigate", view: "Manage Data" });
  expect(screen.getByRole("heading", { name: "Manage Data", level: 1 })).toBeVisible();
  expect(screen.getByText("Preparing reports")).toBeVisible();
  await action("2", { kind: "sources", sources: ["/reports"], output_folder: "/clean" });
  expect(within(screen.getByRole("region", { name: "Folders" })).getByText("/reports")).toBeVisible();
  expect(screen.getByText("/clean")).toBeVisible();
  await action("3", { kind: "policy", policy: {
    mode: "category_tags", blocklist_terms: ["project"], allowlist_terms: [], column_actions: {},
    locale: null, strip_office_metadata: true, neutralize_filenames: true,
  } });
  expect(screen.getByRole("radio", { name: "Category Tags" })).toBeChecked();
  expect(screen.getByRole("textbox", { name: "Corporate Blocklist" })).toHaveValue("project");
  await action("4", { kind: "preview" });
  expect(piiInvoke).toHaveBeenCalledWith("ai_control_action_result", expect.objectContaining({
    actionId: "4", snapshot: expect.objectContaining({ preview_id: "preview" }),
  }));
  expect(screen.getByText("private@example.invalid")).toBeVisible();
  await action("5", { kind: "scrub" });
  expect(within(screen.getByRole("region", {name:"Scrub receipt"})).getByText("Zero-Leak Verified")).toBeVisible();
  expect(piiInvoke).toHaveBeenCalledWith("pii_scrub_run", expect.objectContaining({ previewId: "preview" }));
  await action("6", { kind: "index" });
  expect(invoke).toHaveBeenCalledWith("pipeline_index", expect.objectContaining({ folder: "/reports" }));
  await action("7", { kind: "search", query: "reports", indexed_folder: "/clean" });
  expect(invoke).toHaveBeenCalledWith("pipeline_search", { query: "reports", expectedIndexedFolder: "/clean" });
  expect(screen.getByText("Library search result")).toBeVisible();
  const replies = piiInvoke.mock.calls.filter(([name]) => name.startsWith("ai_control_"));
  expect(JSON.stringify(replies)).not.toContain("private@example.invalid");
  expect(JSON.stringify(replies)).not.toContain("hidden-term");
  await user.click(disconnect);
  expect(piiInvoke).toHaveBeenCalledWith("ai_control_disconnect", undefined);
  expect(screen.queryByText("Preparing reports")).toBeNull();
  expect(disconnect).not.toBeInTheDocument();
});
