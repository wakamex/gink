// The question whether to block someone on Nostr, and report them, and the list of those blocked.
#pragma once
#include <stdbool.h>
#include "gs_ui.h"
#include "gsignal_core.h"

typedef struct {
    int64_t message;  // a message of whoever is to be blocked; 0 while nothing is asked
    char name[128];
    int report;       // what they are to be reported for, 0 for nothing
} block_question;

void block_ask(block_question *q, const gsc_message *by);
// Draws the question over the frame, which is to be complete by then, in a window this wide, and does
// what is answered.
void block_draw(block_question *q, gs_ui *ui, gsc_core *core, float window);

typedef struct {
    int64_t account;  // the account whose list is shown; 0 while none is
    bool stale;       // it is to be read again
    int n, row;
} blocked_list;

void blocked_show(blocked_list *l, int64_t account);
void blocked_draw(blocked_list *l, gs_ui *ui, gsc_core *core);
