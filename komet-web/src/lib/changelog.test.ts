import assert from "node:assert/strict";
import test from "node:test";
import {
  CHANGELOG_CATEGORY_ORDER,
  groupChangelogEntries,
  isChangelogCategory,
  releases,
  type ChangelogEntry,
} from "./data.ts";

test("every release entry has a valid changelog category", () => {
  for (const release of releases) {
    assert.ok(release.entries.length > 0, `${release.version} should have entries`);
    for (const entry of release.entries) {
      assert.ok(
        isChangelogCategory(entry.category),
        `invalid category "${entry.category}" in ${release.version}: ${entry.text}`,
      );
    }
  }
});

test("groupChangelogEntries orders bugs, improvements, features and omits empty categories", () => {
  const entries: ChangelogEntry[] = [
    { category: "features", text: "New feature" },
    { category: "bugs", text: "Fixed crash" },
  ];

  const groups = groupChangelogEntries(entries);
  assert.deepEqual(
    groups.map((g) => g.category),
    ["bugs", "features"],
  );
  assert.deepEqual(
    groups.map((g) => g.label),
    ["Bugs", "Features"],
  );
});

test("isChangelogCategory rejects unknown categories", () => {
  assert.equal(isChangelogCategory("bugs"), true);
  assert.equal(isChangelogCategory("improvements"), true);
  assert.equal(isChangelogCategory("features"), true);
  assert.equal(isChangelogCategory("other"), false);
  assert.equal(isChangelogCategory(""), false);
  assert.deepEqual(CHANGELOG_CATEGORY_ORDER, ["bugs", "improvements", "features"]);
});
