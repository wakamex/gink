// The question whom to write to on Nostr: people the account has written with, chosen from a list,
// others by the public key pasted, and a name when that makes a group.
#pragma once
#include <stdbool.h>
#include "gs_ui.h"
#include "gsignal_core.h"

enum { START_MAX = 64 };  // the most people chosen from the list

typedef struct {
    int64_t account;  // the account the conversation is to be of; 0 while nothing is asked
    bool opening;     // the field of keys is still to be given the keyboard
    bool wrong;       // what was typed was not taken
    char keys[4096], title[128];
    int64_t with[START_MAX];  // the conversations with the people chosen
    int nwith;
    int row;          // the list's row the keys are at
} start_question;

void start_ask(start_question *q, int64_t account);
// Draws the question over the frame, which is to be complete by then. `still` says that no mouse
// button is down or was pressed in this frame. Returns the conversation to open once it is answered, else 0.
int64_t start_draw(start_question *q, gs_ui *ui, gsc_core *core, const gsc_conversation *conversations, int n, bool still);
