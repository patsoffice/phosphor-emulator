#include "util.h"

int __attribute__((noinline)) twice(int v)
{
    return v + v; /* @twice-body */
}
