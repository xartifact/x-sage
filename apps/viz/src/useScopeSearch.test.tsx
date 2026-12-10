import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { useScopeSearch } from "./useScopeSearch";
import { wholeKb } from "./types";

function DirectoryState({ query }: { query: string }) {
  const search = useScopeSearch("demo", "", wholeKb, query, { nodes: [], edges: [] }, () => undefined);
  return <span>{search.pending ? "searching" : search.ids === undefined ? "directory" : "results"}</span>;
}

test("whole-KB keywords wait for ranked search while a blank query immediately browses the directory", () => {
  expect(renderToStaticMarkup(<DirectoryState query="模型" />)).toContain("searching");
  expect(renderToStaticMarkup(<DirectoryState query="  " />)).toContain("directory");
});
