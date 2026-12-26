package demo

// Mul multiplies.
func Mul(a, b int) int {
	return a * b
}

func Add(a, b int) int {
	return a + b
}

func Use() int {
	x := Add(1, 2)
	return Mul(x, 3)
}
