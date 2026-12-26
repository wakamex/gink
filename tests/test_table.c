// Finding Markdown tables in a message's text: zig build test
#include <stdio.h>
#include <string.h>
#include "table.h"

static int failed;
#define CHECK(x) ((x) ? (void)0 : (void)(failed++, printf("%s:%d: %s\n", __FILE__, __LINE__, #x)))

static bool cell_is(const char *text, const table *t, int r, int c, const char *want) {
    table_range at = t->cell[r * t->cols + c];
    return (size_t)(at.end - at.start) == strlen(want) && !strncmp(text + at.start, want, strlen(want));
}

int main(void) {
    const char *text = "Kills:\n| Against | They die | I die |\n|---|---|---|\n| Lasers or no weapon | 90 | 0 |\n| Railguns or Stutterguns | 67 | 0 |\nThat is all";
    table *t = table_find(text, 0);
    CHECK(t && t->rows == 3 && t->cols == 3);
    if (t) {
        CHECK(cell_is(text, t, 0, 0, "Against") && cell_is(text, t, 0, 2, "I die") && cell_is(text, t, 2, 0, "Railguns or Stutterguns") && cell_is(text, t, 2, 1, "67"));
        CHECK(t->align[0] == -1 && t->align[1] == 1 && t->align[2] == 1);  // (columns of numbers go to the right)
        // What is around the table stays text, and its header's bytes take in the line under it.
        CHECK(t->start == 7 && !strcmp(text + t->end, "\nThat is all"));
        CHECK(!strncmp(text + t->row[0].start, "| Against", 9) && !strncmp(text + t->row[0].end, "\n| Lasers", 9));
        CHECK(!table_find(text, t->end + 1));
    }
    table_free(t);

    // No bars at the ends, alignments, an escaped bar, a row short and one long.
    text = "h | a | b\n:-|:-:|-:\nx \\| y | 1\n1|2|3|kept";
    t = table_find(text, 0);
    CHECK(t && t->rows == 3 && t->cols == 4);
    if (t && t->cols == 4) {
        CHECK(cell_is(text, t, 0, 0, "h") && cell_is(text, t, 0, 2, "b") && cell_is(text, t, 0, 3, ""));
        CHECK(t->align[0] == -1 && t->align[1] == 0 && t->align[2] == 1 && t->align[3] == -1);
        CHECK(cell_is(text, t, 1, 0, "x \\| y") && cell_is(text, t, 1, 1, "1") && cell_is(text, t, 1, 2, "") && cell_is(text, t, 2, 3, "kept"));
    }
    table_free(t);
    text = "| | gink |\r\n|:-:|--:|\r\n| b | c |";
    t = table_find(text, 0);
    CHECK(t && t->cols == 2 && t->align[0] == 0 && t->align[1] == 1 && cell_is(text, t, 0, 0, "") && cell_is(text, t, 1, 1, "c"));
    table_free(t);

    // What people write that is not a table.
    CHECK(!table_in(""));
    CHECK(!table_in("a | b"));
    CHECK(!table_in("yes | no\nmaybe | never"));
    CHECK(!table_in("Heading\n---\ntext | more"));
    CHECK(!table_in("a | b\n---"));
    CHECK(!table_in("a | b | c\n---|---"));
    CHECK(!table_in("|\n|"));
    CHECK(!table_in("| a |\n| : |"));
    CHECK(!table_in("```\n| a | b |\n|---|---|\n```"));
    CHECK(table_in("```\ncode\n```\n| a | b |\n|---|---|"));
    if (!failed) printf("tables: all checks passed\n");
    return failed != 0;
}
