#include <string>

int render_count = 0;

typedef unsigned long ItemId;

struct Widget {
    virtual std::string draw() const = 0;
};

class Button : public Widget {
public:
    std::string label;

    std::string draw() const override {
        std::string prefix = "Button: ";
        return prefix + label;
    }
};

std::string render(const Widget& widget) {
    std::string result = widget.draw();
    ++render_count;
    return result;
}
