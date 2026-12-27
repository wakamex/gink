// What the steps of a frame cost, for the core's log of slow frames and its debug port. Main thread only.
#pragma once
#include <stdbool.h>
#include <SDL3/SDL.h>

void timing_begin(void);                          // a frame, or a trial, begins
void timing_add(const char *step, Uint64 since);  // the time since a SDL_GetPerformanceCounter() belongs to a step
double timing_ms(void);                           // since it began
const char *timing_steps(int times);              // "chat list 12.3, draw 4.0": each step's time, divided by `times`

#define TIMED(step, what) do { Uint64 since_ = SDL_GetPerformanceCounter(); what; timing_add(step, since_); } while (0)
