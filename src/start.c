#include "start.h"

#include <SDL3/SDL.h>

enum { SHOWN = 8, KNOWN = 512 };  // rows of the list in view at once, and in it at most

void start_ask(start_question *q, int64_t account) {
    SDL_zerop(q);
    q->account = account, q->opening = true;
}

static int chosen(const start_question *q, int64_t id) {
    for (int i = 0; i < q->nwith; i++)
        if (q->with[i] == id) return i;
    return -1;
}

static int words(const char *s) {
    int n = 0;
    for (bool in = false; *s; s++) {
        bool blank = SDL_isspace((unsigned char)*s) || *s == ',';
        n += !blank && !in, in = !blank;
    }
    return n;
}

int64_t start_draw(start_question *q, gs_ui *ui, gsc_core *core, const gsc_conversation *conversations, int n, bool still) {
    const gs_ui_style *s = gs_ui_style_of(ui);
    int known[KNOWN], nknown = 0;
    int64_t self = gsc_note_to_self(core, q->account);
    for (int i = 0; i < n && nknown < KNOWN; i++)
        if (conversations[i].account == q->account && conversations[i].kind == GSC_DIRECT && !conversations[i].request && conversations[i].id != self) known[nknown++] = i;
    int shown = SDL_min(nknown, SHOWN), people = q->nwith + words(q->keys);
    // (the name's field and the line for what is wrong keep their room, so that nothing moves as they come)
    gs_rect box = gs_inset(gs_ui_modal_begin(ui, 460, (shown + 5 + (shown > 0)) * s->row + 76), 20);
    bool cancel = gs_ui_key(ui, SDLK_ESCAPE, 0);  // (asked before the fields, which would take the key)
    gs_ui_text(ui, gs_cut_top(&box, s->row), "New message on Nostr", s->text_px, s->text, -1);
    if (q->opening && !still) gs_ui_wake(ui, 16);
    else if (q->opening) gs_ui_focus(ui, "start-keys");
    if (gs_ui_input(ui, gs_cut_top(&box, s->row), "start-keys", q->keys, sizeof q->keys, "Public key, npub1...; several for a group", GS_UI_KEEP)) q->wrong = false;
    gs_cut_top(&box, 8);
    if (shown) {
        gs_ui_text(ui, gs_cut_top(&box, s->row), "or people you have written with", s->small_px, s->muted, -1);
        gs_rect list = gs_cut_top(&box, shown * s->row);
        gs_ui_rows rows = gs_ui_list(ui, list, "start-known", nknown, s->row, &q->row);
        gs_ui_clip(ui, &list);
        for (int i = rows.first; i < rows.end; i++) {
            const gsc_conversation *c = &conversations[known[i]];
            gs_rect row = { list.x, rows.y + i * s->row, list.w, s->row };
            int at = chosen(q, c->id);
            if (at >= 0 || gs_ui_hovered(ui, row)) gs_ui_fill(ui, row, at >= 0 ? s->raised : s->border);
            row = gs_inset(row, 8), row.y -= 8, row.h += 16;
            if (at >= 0) gs_ui_text(ui, gs_cut_right(&row, 60), "chosen", s->small_px, s->accent, 1);
            gs_ui_text(ui, row, c->title, s->text_px, s->text, -1);
        }
        gs_ui_clip(ui, NULL);
        gs_ui_list_end(ui);
        if (rows.activated && q->row >= 0 && q->row < nknown) {
            int64_t id = conversations[known[q->row]].id;
            int at = chosen(q, id);
            if (at >= 0) q->with[at] = q->with[--q->nwith];
            else if (q->nwith < START_MAX) q->with[q->nwith++] = id;
        }
    }
    gs_cut_top(&box, 8);
    gs_rect name = gs_cut_top(&box, s->row), wrong = gs_cut_top(&box, s->row), row = gs_cut_bottom(&box, s->row);
    if (people > 1) gs_ui_input(ui, name, "start-title", q->title, sizeof q->title, "The group's name, if it is to have one", GS_UI_KEEP);
    if (q->wrong) gs_ui_text(ui, wrong, "That is not a public key: one starts with npub1.", s->small_px, s->warning, -1);
    bool start = gs_ui_button_primary(ui, gs_cut_right(&row, 84), "Start") || gs_ui_key(ui, SDLK_RETURN, 0) || gs_ui_key(ui, SDLK_KP_ENTER, 0);
    gs_cut_right(&row, 10);
    cancel |= gs_ui_button(ui, gs_cut_right(&row, 84), "Cancel");
    gs_ui_modal_end(ui);
    int64_t started = 0;
    if (start && !cancel && !q->opening && people) {
        started = gsc_start(core, q->account, q->with, q->nwith, q->keys, people > 1 ? q->title : "");
        q->wrong = !started;
    }
    if (still) q->opening = false;
    if (cancel || started) q->account = 0;
    if (start || cancel) gs_ui_wake(ui, 0);
    return started;
}
