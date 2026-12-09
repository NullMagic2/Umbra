#ifndef DEMO_C_H
#define DEMO_C_H

typedef struct Point {
    int x;
    int y;
} Point;

extern int global_scale;
int scale_sum(Point point);

#endif
