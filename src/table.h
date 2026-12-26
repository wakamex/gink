// Markdown tables in a message's text: found, laid out in columns, and drawn among its other lines.
#pragma once
#include <stdbool.h>
#include "gs_ui.h"

enum { TABLE_COLS = 32 };  // a table of more columns is left as text

// The bytes [start, end) of a text.
typedef struct { int start, end; } table_range;

// A table as it stands in the text: its lines, and the cells of each row without the blanks around
// them. A row with fewer cells than the widest has empty ones at its end.
typedef struct {
    int start, end;              // from its header to the end of its last row
    int rows, cols;              // the header is row 0
    table_range *row;            // each row's line; the header's has the line of dashes under it as well
    table_range *cell;           // rows * cols of them, row by row
    signed char align[TABLE_COLS];  // -1 left, 0 centre, 1 right: as the colons under the header say, or
                                 // else to the right where every cell under the header is a number
} table;

// The first table in the text from byte `from`, the start of a line outside any ``` block, or NULL.
// It is one when a line of dashes with as many cells as the line above it stands under that line.
table *table_find(const char *text, int from);
void table_free(table *t);
bool table_in(const char *text);

// What a text is drawn with: its fonts and spans, as gs_ui_text_spans takes them, the same fonts for a
// table's header, the text's size, and the smallest a table's may shrink to.
typedef struct {
    gs_fontset *const *fonts, *const *head;
    int nfonts;
    const gs_ui_text_span *spans;
    int nspans;
    float px, small;
} table_look;

// The height of a text with its tables at a width, and drawing it so. They stand in for
// gs_ui_text_spans_height and gs_ui_text_spans. `group` is the selection group the text is drawn in:
// a drag that began outside a table takes whole rows of it, and one that began in a cell stays there.
float table_text_height(gs_ui *ui, const char *text, float width, const table_look *look);
void table_text(gs_ui *ui, gs_rect r, gs_rect within, const char *group, const char *id, const char *text, SDL_FColor c, const table_look *look, int *from, int *to, int *clicked);
