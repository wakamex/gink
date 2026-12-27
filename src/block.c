#include "block.h"

#include <SDL3/SDL.h>
#include <stdio.h>

// What a report says (NIP-56's words, which the core takes), and how it is put here.
static const char *const reports[] = { "", "spam", "malware", "impersonation", "illegal", "nudity", "profanity", "other" };
static const char *const reported[] = { "Do not report", "Spam", "Malware or a scam link", "Pretending to be someone", "Illegal", "Nudity", "Hateful words", "Something else" };

void block_ask(block_question *q, const gsc_message *by) {
    SDL_zerop(q);
    q->message = by->id;
    SDL_strlcpy(q->name, by->sender[0] ? by->sender : "this person", sizeof q->name);
}

void block_draw(block_question *q, gs_ui *ui, gsc_core *core, float window) {
    const gs_ui_style *s = gs_ui_style_of(ui);
    const float width = SDL_min(460, window - 32), inner = width - 40;
    const char *what = "Nothing they write is shown any more, here or in your other Nostr programs that follow your block list, as 0xchat does. "
                       "A stranger who sends what they sent is blocked too.";
    const char *open = q->report ? "A report is public and signed with your key: anyone can see that you made it, and about whom." : "";
    char title[160];
    snprintf(title, sizeof title, "Block %s?", q->name);
    // (the room for what a report means is kept, so that the buttons stay where they are)
    float said = gs_ui_text_height(ui, what, s->small_px, inner), warned = 3 * s->small_px * 1.5f;
    gs_rect box = gs_inset(gs_ui_modal_begin(ui, width, 3 * s->row + said + warned + 76), 20);
    bool cancel = gs_ui_key(ui, SDLK_ESCAPE, 0);
    gs_ui_text(ui, gs_cut_top(&box, s->row), title, s->text_px, s->text, -1);
    gs_ui_text_wrapped(ui, gs_cut_top(&box, said), what, s->small_px, s->muted);
    gs_cut_top(&box, 12);
    gs_rect row = gs_cut_bottom(&box, s->row), pick = gs_cut_top(&box, s->row);
    gs_ui_text(ui, gs_cut_left(&pick, 76), "Report", s->text_px, s->text, -1);
    gs_ui_dropdown(ui, pick, "block-report", reported, SDL_arraysize(reported), &q->report);
    gs_cut_top(&box, 8);
    gs_ui_text_wrapped(ui, box, open, s->small_px, s->warning);
    bool block = gs_ui_button_primary(ui, gs_cut_right(&row, 84), "Block");
    gs_cut_right(&row, 10);
    cancel |= gs_ui_button(ui, gs_cut_right(&row, 84), "Cancel");
    gs_ui_modal_end(ui);
    if (block && !cancel) gsc_block(core, q->message, reports[q->report]);
    if (block || cancel) q->message = 0, gs_ui_wake(ui, 0);
}

enum { SHOWN = 10, HELD = 1000 };  // rows in view at once, and people in the list at most

void blocked_show(blocked_list *l, int64_t account) { *l = (blocked_list){ .account = account, .stale = true }; }

void blocked_draw(blocked_list *l, gs_ui *ui, gsc_core *core) {
    static gsc_blocked_person people[HELD];  // (their strings are the core's until the list is read again)
    const gs_ui_style *s = gs_ui_style_of(ui);
    if (l->stale) l->n = SDL_min(gsc_blocked(core, l->account, people, HELD), HELD), l->stale = false;
    gs_rect box = gs_inset(gs_ui_modal_begin(ui, 560, (SHOWN + 3) * s->row + 60), 20);
    bool close = gs_ui_key(ui, SDLK_ESCAPE, 0);
    gs_ui_text(ui, gs_cut_top(&box, s->row), "Blocked on Nostr", s->text_px, s->text, -1);
    gs_rect foot = gs_cut_bottom(&box, s->row);
    gs_cut_bottom(&box, 10);
    if (!l->n) gs_ui_text(ui, gs_cut_top(&box, s->row), "Nobody", s->small_px, s->muted, -1);
    int unblock = -1;
    gs_ui_rows rows = gs_ui_list(ui, box, "blocked", l->n, s->row, &l->row);
    gs_ui_clip(ui, &box);
    for (int i = rows.first; i < rows.end; i++) {
        gs_rect row = { box.x, rows.y + i * s->row, box.w, s->row };
        gs_rect button = gs_cut_right(&row, 76);
        button.y += 3, button.h -= 6;
        if (gs_ui_button(ui, button, "Unblock")) unblock = i;
        gs_cut_right(&row, 8);
        gs_ui_text(ui, gs_cut_left(&row, SDL_min(150, row.w * 0.45f)), people[i].name, s->text_px, s->text, -1);
        gs_cut_left(&row, 8);
        // (one blocked for repeating a blocked message is marked, as the user did not do it)
        if (people[i].by_itself) gs_ui_text(ui, gs_cut_right(&row, 56), "repeat", s->small_px, s->accent, 1), gs_cut_right(&row, 8);
        char line[300];
        SDL_strlcpy(line, people[i].text, sizeof line);
        for (char *c = line; *c; c++)
            if (*c == '\n' || *c == '\r' || *c == '\t') *c = ' ';
        gs_ui_text(ui, row, line, s->small_px, s->muted, -1);
    }
    gs_ui_clip(ui, NULL);
    gs_ui_list_end(ui);
    close |= gs_ui_button(ui, gs_cut_right(&foot, 84), "Close");
    gs_ui_modal_end(ui);
    if (unblock >= 0) gsc_unblock(core, l->account, people[unblock].key), l->stale = true, gs_ui_wake(ui, 0);
    if (close) l->account = 0, gs_ui_wake(ui, 0);
}
