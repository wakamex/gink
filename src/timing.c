#include "timing.h"

#include <stdio.h>
#include <string.h>

static struct { const char *name; double ms; } steps[24];
static int nsteps;
static Uint64 began;

static double ms_since(Uint64 then) { return (double)(SDL_GetPerformanceCounter() - then) * 1000.0 / (double)SDL_GetPerformanceFrequency(); }

void timing_begin(void) { nsteps = 0, began = SDL_GetPerformanceCounter(); }
double timing_ms(void) { return ms_since(began); }

void timing_add(const char *step, Uint64 since) {
    int i = 0;
    while (i < nsteps && strcmp(steps[i].name, step)) i++;
    if (i == (int)SDL_arraysize(steps)) return;
    if (i == nsteps) steps[nsteps].name = step, steps[nsteps++].ms = 0;
    steps[i].ms += ms_since(since);
}

const char *timing_steps(int times) {
    static char said[600];
    int n = 0;
    said[0] = 0;
    for (int i = 0; i < nsteps && n < (int)sizeof said - 60; i++) n += snprintf(said + n, sizeof said - (size_t)n, "%s%s %.1f", i ? ", " : "", steps[i].name, steps[i].ms / times);
    return said;
}
