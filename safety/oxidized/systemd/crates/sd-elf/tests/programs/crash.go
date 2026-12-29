package main

import (
	"fmt"
	"os"
	"os/signal"
	"runtime/debug"
	"sync"
	"syscall"
	"time"
)

type shape interface{ area(x int) int }
type square struct{ side *int }

//go:noinline
func (s square) area(x int) int { return *s.side * x }

//go:noinline
func deep(f func(int) int, n int) int {
	if n == 0 {
		return f(3)
	}
	return deep(f, n-1) + 1
}

func main() {
	debug.SetTraceback("crash")
	how := "nil"
	if len(os.Args) > 1 {
		how = os.Args[1]
	}
	var s shape = square{}
	switch how {
	case "nil":
		fmt.Println(deep(func(x int) int { return s.area(x) }, 4))
	case "panic":
		a := []int{1, 2, 3}
		fmt.Println(deep(func(x int) int { return a[x+10] }, 3))
	case "goroutines":
		var wg sync.WaitGroup
		for i := 0; i < 10; i++ {
			wg.Add(1)
			go func() { time.Sleep(time.Hour); wg.Done() }()
		}
		go func() { time.Sleep(time.Second / 10); deep(func(x int) int { return s.area(x) }, 2) }()
		wg.Wait()
	case "abort":
		signal.Reset(syscall.SIGABRT)
		syscall.Kill(os.Getpid(), syscall.SIGABRT)
		time.Sleep(time.Hour)
	}
}
