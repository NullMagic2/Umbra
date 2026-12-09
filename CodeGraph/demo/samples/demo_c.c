#include "demo_c.h"

int global_scale = 2;

static int add(int a, int b) {
    int result = a + b;
    return result;
}

int scale_sum(Point point) {
    int sum = add(point.x, point.y);
    int scaled = sum * global_scale;
    return scaled;
}
