/* Line-table fixture for phosphor-mcp: a three-deep call chain the tests
 * break in and unwind through. The @-markers name lines for the tests,
 * which find them by text rather than by number.
 */
#include "util.h"

volatile unsigned short counter;
volatile unsigned short depth_seen;

static int __attribute__((noinline)) leaf(int x)
{
    depth_seen = x; /* @leaf-store */
    return x + 1;
}

static int __attribute__((noinline)) middle(int x)
{
    int y = leaf(x * 2); /* @middle-call */

    /* @no-code: this comment and the blank line above hold no code */
    return twice(y) + 3; /* @middle-return */
}

int main(void)
{
    for (;;) {
        counter = middle(counter); /* @main-call */
        *(volatile unsigned char *)0x880001 = 0; /* pet the watchdog */
    }
}
