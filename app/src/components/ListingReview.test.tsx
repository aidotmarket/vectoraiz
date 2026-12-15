import {act, fireEvent, render, screen, waitFor} from "@testing-library/react";
import {expect, it, vi} from "vitest";
import {invoke} from "@tauri-apps/api/core";
import {EstateScanReview} from "./ListingReview";

vi.mock("@tauri-apps/api/core", () => ({invoke: vi.fn()}));

it("stages with the reviewed authority revision and withdraws only after confirmation", async () => {
  const current = {pack_id: "pack", generation: "pack-generation", review_hash: "review-hash"};
  const staged = {
    current,
    review: {estate: {
      authority_revision: "authority-revision",
      card: {document_count: 1, table_count: 0, scan_outcome: "no_findings"},
      zip: {sha256: "zip-hash"}, sample: {mode: "none"},
    }},
    member_index: {members: [{name: "member-000001.txt"}]},
  };
  let resolveAuthority!: (authority: {stamp: {revision: string}}) => void;
  const authority = new Promise(resolve => { resolveAuthority = resolve; });
  vi.mocked(invoke).mockImplementation(command => {
    switch (command) {
      case "estate_scan_page": return Promise.resolve({run: "scan", state: "complete", rows: []});
      case "estate_inventory_page": return Promise.resolve({
        rows: [{item_id: 7, root_id: 2, relative_path: "example.txt", kind: "physical_file", format: "txt"}],
        next_cursor: null,
      });
      case "estate_authority_scope": return Promise.resolve({
        scope_ref: "scope-ref", source_count: 1, item_count: 1, child_count: 0, document_sha256: "doc-hash",
      });
      case "estate_review_authority": return authority;
      case "estate_stage_review": return Promise.resolve(staged);
      case "estate_withdraw_authority": return Promise.resolve();
      default: return Promise.reject(new Error(`Unexpected invoke ${command}`));
    }
  });
  const button = (name: string) => screen.getByRole("button", {name});
  localStorage.clear();
  render(<EstateScanReview generation="inventory" />);
  fireEvent.click(await screen.findByRole("checkbox", {name: /example\.txt/}));
  const fields = {
    "Local estate ID": "estate", "Estate name": "Estate", "Seller name": "Seller",
    "Public authority statement": "Reviewed mandate.", "Valid from (UTC)": "2024-02-29",
    "Local mandate document path": "/private/document",
  };
  for (const [label, value] of Object.entries(fields)) {
    fireEvent.change(screen.getByLabelText(label, {exact: true}), {target: {value}});
  }
  fireEvent.click(button("Review scope and document hash"));
  fireEvent.change(await screen.findByLabelText("Date received (UTC)"), {target: {value: "2024-02-29"}});
  fireEvent.change(screen.getByLabelText("Custody action, transformation or exclusion"), {target: {value: "received"}});
  fireEvent.click(screen.getByRole("checkbox", {name: /I attest/}));
  fireEvent.click(button("Confirm mandate and prepare exact preview"));
  expect(invoke).toHaveBeenCalledWith("estate_review_authority", expect.objectContaining({
    generation: "inventory", mandate: expect.objectContaining({scope: "scope-ref"}),
    custodyRecords: [expect.objectContaining({source: 0, received_on: "2024-02-29"})],
  }));
  expect(invoke).not.toHaveBeenCalledWith("estate_stage_review", expect.anything());
  await act(async () => resolveAuthority({stamp: {revision: "authority-revision"}}));
  expect(invoke).toHaveBeenCalledWith("estate_stage_review", {
    generation: "inventory", authorityRevision: "authority-revision",
    selection: {item_ids: [7], identity_terms: [], destination_scope: null},
    cardEdits: {description: "", source_description: "", date_from: null, date_until: null},
    sampleChoice: {mode: "none"},
  });
  expect(localStorage.getItem("vectoraiz.estate-review")).toContain("review-hash");

  fireEvent.click(button("Withdraw local mandate"));
  expect(invoke).not.toHaveBeenCalledWith("estate_withdraw_authority", expect.anything());
  fireEvent.click(button("Cancel withdrawal"));
  expect(screen.queryByRole("button", {name: "Confirm withdrawal"})).toBeNull();
  fireEvent.click(button("Withdraw local mandate"));
  fireEvent.click(button("Confirm withdrawal"));
  expect(vi.mocked(invoke).mock.calls.filter(([command]) => command === "estate_withdraw_authority")).toEqual([
    ["estate_withdraw_authority", {generation: "inventory", revision: "authority-revision"}],
  ]);
  await waitFor(() => expect(localStorage.getItem("vectoraiz.estate-review")).toBeNull());
  expect(screen.queryByRole("button", {name: "Withdraw local mandate"})).toBeNull();
});
