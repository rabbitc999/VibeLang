def total(n: int) -> int:
    return sum(range(1, n + 1))


def run_self_tests() -> None:
    assert total(100) == 5050
    assert total(1) == 1
    assert total(10) == 55
    assert total(0) == 0
    print("self-test: 4 passed")


def main() -> None:
    print(total(100))


if __name__ == "__main__":
    import sys
    if "--self-test" in sys.argv[1:]:
        run_self_tests()
    else:
        main()