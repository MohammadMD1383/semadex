// Semadex-go-debug is Delve as semadex wants it: a debug adapter on stdin and stdout that takes the
// command a person would type, such as `go test ./store -run TestGet`, builds it for debugging and
// runs it under the debugger. It also attaches to a program that runs already.
package main

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"regexp"
	"strings"
	"sync"
	"time"

	"github.com/go-delve/delve/pkg/logflags"
	"github.com/go-delve/delve/service"
	delve "github.com/go-delve/delve/service/dap"
	"github.com/go-delve/delve/service/debugger"
	"github.com/google/go-dap"
)

func main() {
	out := os.Stdout
	os.Stdout = os.Stderr // for anything that prints
	in := os.Stdin
	os.Stdin, _ = os.Open(os.DevNull) // the program gets it, and would read what is for us
	logflags.Setup(false, "", "")
	// An agent can't click to open a value, so show more levels, and fewer elements of each.
	delve.DefaultLoadConfig.MaxVariableRecurse = 3
	delve.DefaultLoadConfig.MaxArrayValues = 20

	near, far := net.Pipe()
	gone := make(chan struct{})
	server := delve.NewServer(&service.Config{
		DisconnectChan: gone,
		Debugger:       debugger.Config{Backend: "default", Foreground: true, CheckGoVersion: false},
	})
	server.RunWithClient(far)

	dir, err := os.MkdirTemp("", "semadex-debug-")
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	p := &proxy{out: out, delve: near, dir: dir, asked: make(map[int]*dap.EvaluateRequest), pauses: make(map[int]bool)}
	done := make(chan struct{})
	go func() {
		p.answers()
		close(done)
	}()
	go p.requests(in)
	<-gone
	server.Stop() // ends the program
	<-done
	os.RemoveAll(dir)
}

// A proxy sits between the client and Delve.
type proxy struct {
	mu        sync.Mutex // for out, asked and pauses
	asked     map[int]*dap.EvaluateRequest
	optimized bool         // whether the function looked at last is
	pauses    map[int]bool // not answered yet
	out       *os.File
	writes    sync.Mutex // for delve
	delve     net.Conn
	dir       string // for what it builds
}

// requests passes on what the client asks. `launch` and `attach` are translated.
func (p *proxy) requests(in *os.File) {
	ctx, cancel := context.WithCancel(context.Background())
	messages := make(chan []byte, 100)
	go func() {
		defer close(messages)
		defer cancel() // a build
		r := bufio.NewReader(in)
		for {
			m, err := dap.ReadBaseMessage(r)
			if err != nil {
				return
			}
			var head dap.Request
			if json.Unmarshal(m, &head) == nil && head.Command == "disconnect" {
				cancel()
			}
			messages <- m
		}
	}()
	for m := range messages {
		var request struct {
			dap.Request
			Arguments json.RawMessage `json:"arguments"`
		}
		if json.Unmarshal(m, &request) == nil && request.Command == "attach" {
			config, err := attach(ctx, request.Arguments)
			if err != nil {
				p.refuse(request.Request, err)
				continue
			}
			request.Arguments, _ = json.Marshal(config)
			m, _ = json.Marshal(request)
		}
		if request.Command == "launch" {
			p.tell(&dap.ProgressStartEvent{Event: event("progressStart"), Body: dap.ProgressStartEventBody{ProgressId: "build", Title: "Building"}})
			config, err := launch(ctx, p.dir, request.Arguments)
			p.tell(&dap.ProgressEndEvent{Event: event("progressEnd"), Body: dap.ProgressEndEventBody{ProgressId: "build"}})
			if err != nil {
				p.refuse(request.Request, err)
				continue
			}
			request.Arguments, _ = json.Marshal(config)
			m, _ = json.Marshal(request)
		}
		if request.Command == "pause" {
			p.insist(request.Seq, m)
		}
		var question dap.EvaluateRequest
		if json.Unmarshal(m, &question) == nil && question.Command == "evaluate" {
			question.Arguments.Context = "variables" // values in full
			if assignment.MatchString(question.Arguments.Expression) {
				question.Arguments.Expression = "call " + question.Arguments.Expression
			}
			m, _ = json.Marshal(question)
			p.mu.Lock()
			p.asked[question.Seq] = &question
			p.mu.Unlock()
		}
		if p.pass(m) != nil {
			return
		}
	}
	p.delve.Close()
}

func (p *proxy) pass(m []byte) error {
	p.writes.Lock()
	defer p.writes.Unlock()
	return dap.WriteBaseMessage(p.delve, m)
}

// insist repeats a `pause` that gets no answer. After it attached to a program that uses shared
// libraries, Delve takes a pause for the wish to end a download, although none is going on, and says
// nothing. Only a stop makes it forget that. So this sets no breakpoints, for which it stops for a
// moment.
func (p *proxy) insist(seq int, m []byte) {
	p.mu.Lock()
	p.pauses[seq] = true
	p.mu.Unlock()
	time.AfterFunc(300*time.Millisecond, func() {
		p.mu.Lock()
		waits := p.pauses[seq]
		p.mu.Unlock()
		if waits {
			none := &dap.SetFunctionBreakpointsRequest{Request: dap.Request{ProtocolMessage: dap.ProtocolMessage{Seq: ours, Type: "request"}, Command: "setFunctionBreakpoints"}}
			none.Arguments.Breakpoints = []dap.FunctionBreakpoint{}
			if stop, err := json.Marshal(none); err == nil && p.pass(stop) == nil {
				p.pass(m)
			}
		}
	})
}

// ours is the number of requests that the client knows nothing of.
const ours = -1

func event(name string) dap.Event {
	return dap.Event{ProtocolMessage: dap.ProtocolMessage{Type: "event"}, Event: name}
}

func (p *proxy) tell(m dap.Message) {
	p.mu.Lock()
	defer p.mu.Unlock()
	dap.WriteProtocolMessage(p.out, m)
}

// refuse answers a launch or attach that failed, and ends the session.
func (p *proxy) refuse(request dap.Request, err error) {
	message := &dap.ErrorResponse{}
	message.Type, message.Command, message.RequestSeq = "response", request.Command, request.Seq
	message.Message = err.Error()
	message.Body.Error = &dap.ErrorMessage{Id: 1, Format: err.Error(), ShowUser: true}
	end := &dap.TerminatedEvent{}
	end.Type, end.Event.Event = "event", "terminated"
	p.mu.Lock()
	defer p.mu.Unlock()
	dap.WriteProtocolMessage(p.out, message)
	dap.WriteProtocolMessage(p.out, end)
}

// `total = 3`, but not `total == 3` or `f(a == b)`
var assignment = regexp.MustCompile(`^[^=!<>:("]+=[^=]`)

// response mends an answer of Delve; nil means that nobody should see it.
func (p *proxy) response(head dap.Response, m []byte) []byte {
	p.mu.Lock()
	question := p.asked[head.RequestSeq]
	delete(p.asked, head.RequestSeq)
	delete(p.pauses, head.RequestSeq)
	p.mu.Unlock()
	switch {
	case head.RequestSeq == ours:
		return nil
	case !head.Success:
		var failed dap.ErrorResponse
		if json.Unmarshal(m, &failed) != nil || failed.Body.Error == nil {
			return m
		}
		// Delve runs functions only when told so.
		if question != nil && !strings.HasPrefix(question.Arguments.Expression, "call ") && strings.Contains(failed.Body.Error.Format, "without using 'call'") {
			question.Arguments.Expression = "call " + question.Arguments.Expression
			if again, err := json.Marshal(question); err == nil {
				p.mu.Lock()
				p.asked[question.Seq] = question
				p.mu.Unlock()
				go p.pass(again)
				return nil
			}
		}
		_, detail, _ := strings.Cut(failed.Body.Error.Format, ": ")
		if detail != "" {
			failed.Message += ": " + detail
			if question != nil {
				p.mu.Lock()
				failed.Message += hint(detail, question.Arguments.Expression, p.optimized)
				p.mu.Unlock()
			}
			m, _ = json.Marshal(failed)
		}
	case head.Command == "evaluate":
		var answer dap.EvaluateResponse
		if json.Unmarshal(m, &answer) != nil {
			return m
		}
		if !strings.Contains(answer.Body.Result, "...") {
			// The value is there in full; its parts would only repeat it.
			answer.Body.VariablesReference = 0
		}
		if answer.Body.Result == "" {
			answer.Body.Result = "done"
		}
		answer.Body.Result = gone.ReplaceAllString(answer.Body.Result, optimizedAway)
		m, _ = json.Marshal(answer)
	case head.Command == "scopes":
		var scopes dap.ScopesResponse
		if json.Unmarshal(m, &scopes) == nil {
			p.mu.Lock()
			for i := range scopes.Body.Scopes {
				s := &scopes.Body.Scopes[i]
				if name, ok := strings.CutSuffix(s.Name, " (warning: optimized function)"); ok {
					p.optimized = true
					s.Name = name + " (the program is optimized; build it with " + allValues + " to see all of them)"
				} else if i == 0 {
					p.optimized = false
				}
			}
			p.mu.Unlock()
			m, _ = json.Marshal(scopes)
		}
	case head.Command == "variables":
		var list dap.VariablesResponse
		if json.Unmarshal(m, &list) == nil {
			for i := range list.Body.Variables {
				v := &list.Body.Variables[i]
				v.Value = gone.ReplaceAllString(v.Value, optimizedAway)
			}
			m, _ = json.Marshal(list)
		}
	case head.Command == "threads":
		var threads dap.ThreadsResponse
		if json.Unmarshal(m, &threads) == nil && len(threads.Body.Threads) == 1 && threads.Body.Threads[0].Id <= 0 {
			// While the program runs there is only a stand-in. `pause` stops all, whatever the number.
			threads.Body.Threads[0].Id = 1
			m, _ = json.Marshal(threads)
		}
	case head.Command == "stackTrace":
		var stack dap.StackTraceResponse
		if json.Unmarshal(m, &stack) == nil {
			if n := raised(stack.Body.StackFrames); n > 0 {
				stack.Body.StackFrames = stack.Body.StackFrames[n:]
				stack.Body.TotalFrames = max(stack.Body.TotalFrames-n, 0)
				m, _ = json.Marshal(stack)
			}
		}
	}
	return m
}

const (
	allValues     = "-gcflags='all=-N -l'"
	optimizedAway = "(optimized away)"
)

// What Delve says when the compiler kept a value nowhere at this place.
var gone = regexp.MustCompile(`\(unreadable (?:could not find loclist entry at \w+ for address \w+|empty OP stack)\)`)

var called = regexp.MustCompile(`^(?:call )?\s*[\w.]+\(`)

// hint says why Delve could not evaluate an expression, and what can be done.
func hint(detail, expression string, optimized bool) string {
	switch {
	case strings.Contains(detail, "escaping pointer"):
		return "; the function may keep that pointer, which only values on the heap allow, such as one that the program made with & or new and passed on"
	case optimized && (strings.Contains(detail, "is not a function") || strings.Contains(detail, "optimized function") || strings.Contains(detail, "could not find symbol")):
		return "; the program is optimized, so it may only be missing here: build it with " + allValues
	case called.MatchString(expression) && (strings.Contains(detail, "could not find symbol") || strings.Contains(detail, "has no function")):
		return "; a function that the program never calls is not in it, even if the source has it"
	}
	return ""
}

// raised counts the calls on top of the place in the project's code: the runtime's own, and after a
// panic also the functions deferred until then.
func raised(frames []dap.StackFrame) int {
	n := 0
	if len(frames) > 0 && frames[0].Name == "runtime.fatalpanic" {
		for i, f := range frames {
			if f.Name == "runtime.gopanic" {
				n = i
			}
		}
	}
	for n < len(frames) && strings.HasPrefix(frames[n].Name, "runtime.") {
		n++
	}
	if n == len(frames) {
		return 0
	}
	return n
}

// answers passes on what Delve says.
func (p *proxy) answers() {
	r := bufio.NewReader(p.delve)
	for {
		m, err := dap.ReadBaseMessage(r)
		if err != nil {
			return
		}
		var event dap.OutputEvent
		if json.Unmarshal(m, &event) == nil && event.Event.Event == "output" {
			switch _, text, ok := strings.Cut(event.Body.Output, "]: "); {
			// `> [Go 1]: text`, where Go 1 is the goroutine
			case ok && event.Body.Source != nil && strings.HasPrefix(event.Body.Output, "> ["):
				event.Body.Output, event.Body.Category = text, "console"
				m, _ = json.Marshal(event)
			case event.Body.Category == "console": // its own remarks
				continue
			}
		}
		var head dap.Response
		if json.Unmarshal(m, &head) == nil && head.Type == "response" {
			if m = p.response(head, m); m == nil {
				continue
			}
		}
		p.mu.Lock()
		err = dap.WriteBaseMessage(p.out, m)
		p.mu.Unlock()
		if err != nil {
			return
		}
	}
}
