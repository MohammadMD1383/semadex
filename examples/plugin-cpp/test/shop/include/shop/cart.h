#pragma once
#include <string>
#include <vector>

namespace shop {

/// Something with a price.
class Priced {
public:
    virtual ~Priced() = default;
    virtual int price() const = 0;
};

class Item : public Priced {
public:
    Item(std::string name, int price) : name_(std::move(name)), price_(price) {}
    int price() const override { return price_; }

private:
    std::string name_;
    int price_;
};

/// What a customer wants to buy.
class Cart {
public:
    void add(const Item& item);
    int total() const;

private:
    std::vector<Item> items_;
};

} // namespace shop
