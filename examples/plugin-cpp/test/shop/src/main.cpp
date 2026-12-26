#include "shop/cart.h"

int main() {
    shop::Cart cart;
    cart.add(shop::Item("tea", 3));
    cart.add(shop::Item("cup", 4));
    return cart.total() == 7 ? 0 : 1;
}
