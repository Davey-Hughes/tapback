#pragma once

namespace tapback {

// Aggregates lambdas into a single callable for std::visit over UniFFI variant enums.
template <class... Ts> struct overloaded : Ts... {
    using Ts::operator()...;
};

template <class... Ts> overloaded(Ts...) -> overloaded<Ts...>;

} // namespace tapback
