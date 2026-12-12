namespace shipping {
int cents(int grams) { return grams * 3 + 5; }
int quote(int grams) { return cents(grams); }
int rush(int grams) { return quote(grams) + 25; }
} // namespace shipping

namespace rewards {
int cents(int points) { return points * 10; }
int credit(int points) { return cents(points); }
} // namespace rewards

// Historical comment mentions cents(0).
const char *unit = "cents";
int main() { return shipping::rush(2) + rewards::credit(1); }
