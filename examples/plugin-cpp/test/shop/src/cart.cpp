#include "shop/cart.h"

namespace shop {

void Cart::add(const Item& item) { items_.push_back(item); }

int Cart::total() const {
    int sum = 0;
    for (const auto& item : items_) sum += item.price();
    return sum;
}

} // namespace shop
