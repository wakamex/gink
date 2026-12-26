#include "table.h"
#include <SDL3/SDL.h>
#include <limits.h>
#include <math.h>
#include <stdio.h>
#include <string.h>
#include "gs_text.h"

// ---- Finding a table ----

static bool blank(char c) { return c == ' ' || c == '\t' || c == '\r'; }

static int line_end(const char *s, int at) {
    while (s[at] && s[at] != '\n') at++;
    return at;
}

// The next "|" that parts two cells in [at, end), or end. (One written "\|" is part of its cell.)
static int next_bar(const char *s, int at, int end) {
    while (at < end && (s[at] != '|' || (at > 0 && s[at - 1] == '\\'))) at++;
    return at;
}

// The cells of the line [at, end), into `out` when it is given: how many, 0 when nothing parts it.
static int cells_of(const char *s, int at, int end, table_range *out, int max) {
    while (at < end && blank(s[at])) at++;
    while (end > at && blank(s[end - 1])) end--;
    if (next_bar(s, at, end) == end) return 0;
    if (s[at] == '|') at++;
    int n = 0;
    while (at < end) {
        int bar = next_bar(s, at, end), a = at, b = bar;
        while (a < b && blank(s[a])) a++;
        while (b > a && blank(s[b - 1])) b--;
        if (out && n < max) out[n] = (table_range){ a, b };
        n++, at = bar + 1;
    }
    return n;
}

// Whether a line is the one of dashes under a header of `cols` cells, and how it aligns each: 2 where
// it does not say.
static bool dashes(const char *s, int at, int end, int cols, signed char *align) {
    table_range cell[TABLE_COLS];
    if (cells_of(s, at, end, cell, TABLE_COLS) != cols) return false;
    for (int c = 0; c < cols; c++) {
        int a = cell[c].start, b = cell[c].end;
        bool left = a < b && s[a] == ':', right = a < b && s[b - 1] == ':';
        a += left, b -= right;
        if (a >= b) return false;
        for (; a < b; a++) if (s[a] != '-') return false;
        align[c] = left && right ? 0 : right ? 1 : left ? -1 : 2;
    }
    return true;
}

static bool number(const char *s, table_range r) {
    bool digit = false;
    for (int i = r.start; i < r.end; i++) {
        if (s[i] >= '0' && s[i] <= '9') digit = true;
        else if (!strchr(".,:%+-$~x ", s[i])) return false;
    }
    return digit;
}

static bool fence(const char *s, int at) {
    while (blank(s[at])) at++;
    return !strncmp(s + at, "```", 3);
}

// The table whose header is the line at `at`, with the line of dashes ending at `under`.
static table *read_table(const char *s, int at, int under, const signed char *align) {
    int rows = 1, cols = cells_of(s, at, line_end(s, at), NULL, 0), end = under;
    while (s[end]) {
        int n = cells_of(s, end + 1, line_end(s, end + 1), NULL, 0);
        if (!n || n > TABLE_COLS) break;
        cols = SDL_max(cols, n), rows++, end = line_end(s, end + 1);
    }
    table *t = SDL_calloc(1, sizeof *t);
    if (!t) return NULL;
    *t = (table){ .start = at, .end = end, .rows = rows, .cols = cols };
    t->row = SDL_calloc((size_t)rows, sizeof *t->row), t->cell = SDL_calloc((size_t)rows * (size_t)cols, sizeof *t->cell);
    if (!t->row || !t->cell) { table_free(t); return NULL; }
    for (int r = 0, line = at; r < rows; r++) {
        int stop = line_end(s, line);
        cells_of(s, line, stop, t->cell + r * cols, cols);
        t->row[r] = (table_range){ line, r ? stop : under };
        line = t->row[r].end + 1;
    }
    for (int c = 0; c < cols; c++) {
        bool numbers = false;
        for (int r = 1; r < rows; r++) {
            table_range cell = t->cell[r * cols + c];
            if (cell.start == cell.end) continue;
            if (!(numbers = number(s, cell))) break;
        }
        t->align[c] = align[c] != 2 ? align[c] : numbers ? 1 : -1;
    }
    return t;
}

table *table_find(const char *text, int from) {
    if (!strchr(text + from, '|')) return NULL;
    bool fenced = false;
    for (int at = from; text[at]; ) {
        int end = line_end(text, at);
        if (!text[end]) break;
        if (fence(text, at)) fenced = !fenced;
        else if (!fenced) {
            signed char align[TABLE_COLS];
            memset(align, 2, sizeof align);
            int cols = cells_of(text, at, end, NULL, 0), under = line_end(text, end + 1);
            if (cols > 0 && cols <= TABLE_COLS && dashes(text, end + 1, under, cols, align)) return read_table(text, at, under, align);
        }
        at = end + 1;
    }
    return NULL;
}

void table_free(table *t) {
    if (t) SDL_free(t->row), SDL_free(t->cell), SDL_free(t);
}

bool table_in(const char *text) {
    table *t = table_find(text, 0);
    table_free(t);
    return t != NULL;
}

// ---- Laying out ----

static const float PAD = 6, VPAD = 2;  // inside each cell, across and down

// A line of a cell: its bytes, the same as a string of its own, and its width.
typedef struct { table_range at; char *text; float width; } cell_line;
typedef struct { cell_line *lines; int count; } cell_text;

// A stretch of the text: a table, or the lines between two as a string of their own.
typedef struct {
    table_range at;
    char *text;                  // NULL for a table
    float height;
    table *t;
    cell_text *cells;            // as t->cell
    float *row_h, col_w[TABLE_COLS], px;
} stretch;

// Texts as they were last laid out, for the frames that draw them again (the oldest goes first).
typedef struct { Uint64 key; stretch *part; int count; float height; } layout;
static layout kept[24];
static int next_kept;

static char *copy_of(const char *s, table_range r) {
    char *copy = SDL_malloc((size_t)(r.end - r.start) + 1);
    if (copy) memcpy(copy, s + r.start, (size_t)(r.end - r.start)), copy[r.end - r.start] = 0;
    return copy;
}

// The spans of the text that fall in `r`, counted from its start: how many, and which each was.
static int spans_in(const table_look *look, table_range r, gs_ui_text_span *out, int *which, int max) {
    int n = 0;
    for (int i = 0; i < look->nspans && n < max; i++) {
        gs_ui_text_span s = look->spans[i];
        s.start = SDL_max(s.start, r.start) - r.start, s.end = SDL_min(s.end, r.end) - r.start;
        if (s.start < s.end) which[n] = i, out[n++] = s;
    }
    return n;
}

enum { SPANS = 176 };  // the most a message's text has, with room for its links

// Part of the text broken into lines at a width, in its fonts, in pixels. Free with gs_wrap_free.
static gs_wrap *broken(gs_ui *ui, const char *text, table_range r, gs_fontset *const *fonts, const table_look *look, float px, float width) {
    gs_ui_text_span spans[SPANS];
    gs_text_run runs[SPANS];
    int which[SPANS], n = spans_in(look, r, spans, which, SPANS), nruns = 0;
    for (int i = 0; i < n; i++)
        if (spans[i].font) runs[nruns++] = (gs_text_run){ spans[i].start, spans[i].end, spans[i].font };
    char *copy = copy_of(text, r);
    gs_wrap *w = copy ? gs_fontsets_wrap(fonts, look->nfonts, runs, nruns, px * gs_ui_scale(ui), copy, width * gs_ui_scale(ui)) : NULL;
    SDL_free(copy);
    return w;
}

static float width_of(gs_ui *ui, const char *text, table_range r, gs_fontset *const *fonts, const table_look *look, float px) {
    gs_wrap *w = r.start < r.end ? broken(ui, text, r, fonts, look, px, 1e6f) : NULL;
    float width = w ? ceilf(w->lines[0].width / gs_ui_scale(ui)) + 1 : 0;  // (rounded up, so that it fits in what it asks for)
    gs_wrap_free(w);
    return width;
}

// The columns of a table: as wide as their cells when those fit in `width`. Otherwise each has at least
// its widest word and a share of the rest by how much more it needs, in text shrunk as far as `small`
// when the words do not fit; past that the words are broken as well. A word longer than most, such as
// a web address, is broken rather than let it take the other columns' room.
static void lay_columns(gs_ui *ui, const char *text, stretch *p, float width, const table_look *look) {
    const table *t = p->t;
    for (p->px = look->px;; p->px = SDL_max(look->small, p->px * 0.9f)) {
        float least[TABLE_COLS] = { 0 }, most[TABLE_COLS] = { 0 }, need = 0, full = 0, room = 2 * PAD + 1;  // (and the line between two)
        for (int c = 0; c < t->cols; c++) {
            for (int r = 0; r < t->rows; r++) {
                table_range cell = t->cell[r * t->cols + c];
                gs_fontset *const *fonts = r ? look->fonts : look->head;
                most[c] = SDL_max(most[c], width_of(ui, text, cell, fonts, look, p->px));
                for (int a = cell.start, b; a < cell.end; a = b + 1) {
                    for (b = a; b < cell.end && text[b] != ' '; b++) {}
                    least[c] = SDL_max(least[c], SDL_min(width_of(ui, text, (table_range){ a, b }, fonts, look, p->px), p->px * 12));
                }
            }
            least[c] += room, most[c] += room, need += least[c], full += most[c];
        }
        if (full > width && need > width && p->px > look->small) continue;
        for (int c = 0; c < t->cols; c++)
            p->col_w[c] = full <= width ? most[c] : need <= width ? least[c] + (width - need) * (most[c] - least[c]) / (full - need) : least[c] * width / need;
        return;
    }
}

static void lay_table(gs_ui *ui, const char *text, stretch *p, float width, const table_look *look) {
    const table *t = p->t;
    lay_columns(ui, text, p, width, look);
    float line = gs_ui_line_height(ui, p->px);
    p->cells = SDL_calloc((size_t)t->rows * (size_t)t->cols, sizeof *p->cells), p->row_h = SDL_calloc((size_t)t->rows, sizeof *p->row_h);
    if (!p->cells || !p->row_h) return;
    p->height = 1;  // (the line under the header)
    for (int r = 0; r < t->rows; r++) {
        int tallest = 1;
        for (int c = 0; c < t->cols; c++) {
            table_range cell = t->cell[r * t->cols + c];
            cell_text *out = &p->cells[r * t->cols + c];
            gs_wrap *w = cell.start < cell.end ? broken(ui, text, cell, r ? look->fonts : look->head, look, p->px, SDL_max(p->col_w[c] - 2 * PAD - 1, 1)) : NULL;
            if (w && (out->lines = SDL_calloc((size_t)w->count, sizeof *out->lines))) out->count = w->count;
            for (int k = 0; k < out->count; k++) {
                table_range at = { cell.start + w->lines[k].start, cell.start + w->lines[k].end };
                out->lines[k] = (cell_line){ at, copy_of(text, at), ceilf(w->lines[k].width / gs_ui_scale(ui)) + 1 };
            }
            gs_wrap_free(w);
            tallest = SDL_max(tallest, out->count);
        }
        p->row_h[r] = tallest * line + 2 * VPAD, p->height += p->row_h[r];
    }
}

static void forget(layout *l) {
    for (int i = 0; i < l->count; i++) {
        stretch *p = &l->part[i];
        for (int k = 0; p->cells && k < p->t->rows * p->t->cols; k++) {
            for (int j = 0; j < p->cells[k].count; j++) SDL_free(p->cells[k].lines[j].text);
            SDL_free(p->cells[k].lines);
        }
        SDL_free(p->cells), SDL_free(p->row_h), SDL_free(p->text), table_free(p->t);
    }
    SDL_free(l->part);
    *l = (layout){ 0 };
}

static stretch *add(layout *l) {
    stretch *more = SDL_realloc(l->part, (size_t)(l->count + 1) * sizeof *more);
    if (!more) return NULL;
    l->part = more, more[l->count] = (stretch){ 0 };
    return &more[l->count++];
}

static float gap(const table_look *look) { return SDL_roundf(look->px * 0.4f); }  // between a table and what is above or below it

// The text's lines in `r`, without the empty ones at its ends, which the gap beside a table stands for.
static void add_lines(gs_ui *ui, layout *l, const char *text, table_range r, float width, const table_look *look) {
    while (r.start < r.end && text[r.start] == '\n') r.start++;
    while (r.end > r.start && text[r.end - 1] == '\n') r.end--;
    stretch *p = r.start < r.end ? add(l) : NULL;
    if (!p) return;
    gs_ui_text_span spans[SPANS];
    int which[SPANS], n = spans_in(look, r, spans, which, SPANS);
    p->at = r, p->text = copy_of(text, r);
    if (p->text) p->height = gs_ui_text_spans_height(ui, p->text, look->px, width, look->fonts, look->nfonts, spans, n);
}

static const layout *laid(gs_ui *ui, const char *text, float width, const table_look *look) {
    Uint64 key = 1469598103934665603ull;
    for (const char *p = text; *p; p++) key = (key ^ (unsigned char)*p) * 1099511628211ull;
    for (int i = 0; i < look->nspans; i++)
        if (look->spans[i].font) key = (((key ^ (Uint64)look->spans[i].start) * 1099511628211ull ^ (Uint64)look->spans[i].end) * 1099511628211ull ^ (Uint64)look->spans[i].font) * 1099511628211ull;
    for (int i = 0; i < look->nfonts; i++) key = (key ^ (Uint64)(uintptr_t)look->fonts[i]) * 1099511628211ull;
    float measures[] = { width, look->px, look->small, gs_ui_line_height(ui, look->px), gs_ui_scale(ui) };
    for (int k = 0; k < (int)SDL_arraysize(measures); k++) key = (key ^ (Uint64)(Sint64)(measures[k] * 64)) * 1099511628211ull;
    for (int i = 0; i < (int)SDL_arraysize(kept); i++)
        if (kept[i].part && kept[i].key == key) return &kept[i];
    layout *l = &kept[next_kept];
    next_kept = (next_kept + 1) % (int)SDL_arraysize(kept);
    forget(l);
    l->key = key;
    int at = 0;
    for (table *t; (t = table_find(text, at)); at = t->end + (text[t->end] == '\n')) {
        add_lines(ui, l, text, (table_range){ at, t->start }, width, look);
        stretch *p = add(l);
        if (!p) { table_free(t); break; }
        p->at = (table_range){ t->start, t->end }, p->t = t;
        lay_table(ui, text, p, width, look);
    }
    add_lines(ui, l, text, (table_range){ at, (int)strlen(text) }, width, look);
    for (int i = 0; i < l->count; i++) l->height += l->part[i].height + (i ? gap(look) : 0);
    return l;
}

float table_text_height(gs_ui *ui, const char *text, float width, const table_look *look) { return laid(ui, text, width, look)->height; }

// ---- Drawing and selecting ----

// What is selected in the text, and what the stretches drawn make of it.
typedef struct {
    int from, to;                // what was, in order
    int lo, hi;                  // all that is now
    bool changed;
} picking;

static bool overlaps(const picking *k, table_range r) { return k->from < r.end && k->to > r.start; }

// Takes what gesso gave for a stretch at `r`, given what it was passed, both counted from its start.
static void pick(picking *k, table_range r, int was_from, int was_to, int from, int to) {
    int lo = SDL_min(from, to), hi = SDL_max(from, to);
    if (lo != was_from || hi != was_to) k->changed = true;
    if (lo < hi) k->lo = SDL_min(k->lo, r.start + lo), k->hi = SDL_max(k->hi, r.start + hi);
}

// Draws the lines `r` of the text, a string of their own, as text that is selected in.
static void draw_lines(gs_ui *ui, gs_rect at, const char *id, const char *own, table_range r, float px, SDL_FColor c, gs_fontset *const *fonts, const table_look *look, picking *k, int *clicked) {
    gs_ui_text_span spans[SPANS];
    int which[SPANS], n = spans_in(look, r, spans, which, SPANS), link = -1;
    bool some = overlaps(k, r);
    int was_from = some ? SDL_max(k->from, r.start) - r.start : 0, was_to = some ? SDL_min(k->to, r.end) - r.start : 0, from = was_from, to = was_to;
    gs_ui_text_spans(ui, at, id, own, px, c, fonts, look->nfonts, spans, n, &from, &to, &link);
    pick(k, r, was_from, was_to, from, to);
    if (link >= 0 && link < n) *clicked = which[link];
}

static void draw_table(gs_ui *ui, gs_rect at, gs_rect within, const char *group, const char *id, const stretch *p, SDL_FColor c, const table_look *look, picking *rows, picking *cells, int *clicked) {
    const table *t = p->t;
    const gs_ui_style *s = gs_ui_style_of(ui);
    if (!p->cells || !p->row_h) return;
    float width = 0, line = gs_ui_line_height(ui, p->px), y = at.y;
    for (int col = 0; col < t->cols; col++) width += p->col_w[col];
    char name[96];
    for (int r = 0; r < t->rows; y += p->row_h[r] + (r == 0), r++) {
        // A drag that began outside the table takes a row once it is past the row's middle. gesso knows
        // where in a text a drag is by its height on the page alone, and cells stand side by side, so
        // what it is given for the row is a mark there, a character small and out of sight.
        snprintf(name, sizeof name, "%s-%d-%d", id, p->at.start, r);
        int had = rows->from <= t->row[r].start && rows->to >= t->row[r].end, from = 0, to = had;
        gs_ui_text_spans(ui, (gs_rect){ -1e5f, y + p->row_h[r] / 2, 10, 1 }, name, ".", 1, c, NULL, 0, NULL, 0, &from, &to, NULL);
        bool has = from != to;
        if (has != had) rows->changed = true;
        if (has) rows->lo = SDL_min(rows->lo, t->row[r].start), rows->hi = SDL_max(rows->hi, t->row[r].end);
        if (y + p->row_h[r] < within.y || y > within.y + within.h) continue;
        if (r && r % 2 == 0) gs_ui_fill(ui, (gs_rect){ at.x, y, width, p->row_h[r] }, s->panel);
        float x = at.x;
        for (int col = 0; col < t->cols; x += p->col_w[col++]) {
            const cell_text *cell = &p->cells[r * t->cols + col];
            float inner = p->col_w[col] - 2 * PAD - 1;
            snprintf(name, sizeof name, "%s-%d-%d-%d", id, p->at.start, r, col);
            gs_ui_select_group(ui, name);  // (its lines are selected across as one)
            for (int k = 0; k < cell->count; k++) {
                const cell_line *l = &cell->lines[k];
                // (a line set to the left has the whole width, in which one read from the right goes to its side)
                float shift = t->align[col] < 0 ? 0 : SDL_max(0, inner - l->width) / (t->align[col] ? 1 : 2);
                char own[112];
                snprintf(own, sizeof own, "%s-%d", name, k);
                if (l->text) draw_lines(ui, (gs_rect){ x + PAD + shift, y + VPAD + k * line, inner - shift + 1, line }, own, l->text, l->at, p->px, c, r ? look->fonts : look->head, look, cells, clicked);
            }
            gs_ui_select_group(ui, group);
        }
        if (r == 0) gs_ui_fill(ui, (gs_rect){ at.x, y + p->row_h[0], width, 1 }, s->muted);
    }
    for (int col = 0; col + 1 < t->cols; col++) {
        at.x += p->col_w[col];
        gs_ui_fill(ui, (gs_rect){ at.x - 1, at.y, 1, y - at.y }, s->border);
    }
}

void table_text(gs_ui *ui, gs_rect r, gs_rect within, const char *group, const char *id, const char *text, SDL_FColor c, const table_look *look, int *from, int *to, int *clicked) {
    const layout *l = laid(ui, text, r.w, look);
    // (a drag is in one cell or across lines and rows, never both, so each is gathered by itself)
    picking lines = { SDL_min(*from, *to), SDL_max(*from, *to), INT_MAX, 0, false }, cells = lines;
    *clicked = -1;
    for (int i = 0; i < l->count; i++) {
        const stretch *p = &l->part[i];
        gs_rect at = { r.x, r.y, r.w, p->height };
        char name[80];
        snprintf(name, sizeof name, "%s-%d", id, p->at.start);
        if (p->t) draw_table(ui, at, within, group, id, p, c, look, &lines, &cells, clicked);
        else if (p->text) draw_lines(ui, at, name, p->text, p->at, look->px, c, look->fonts, look, &lines, clicked);
        r.y += p->height + gap(look);
    }
    const picking *k = cells.changed ? &cells : lines.changed ? &lines : NULL;
    if (k) *from = k->hi ? k->lo : 0, *to = k->hi;
}
