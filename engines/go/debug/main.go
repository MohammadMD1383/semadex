// Semadex-go-debug is Delve as semadex wants it: a debug adapter on stdin and stdout that takes the
// command a person would type, such as `go test ./store -run TestGet`, builds it for debugging and
// runs it under the debugger.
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

	"github.com/go-delve/delve/pkg/logflags"
	"github.com/go-delve/delve/service"
	delve "github.com/go-delve/delve/service/dap"
	"github.com/go-delve/delve/service/debugger"
	"github.com/google/go-dap"
)

func main() {
	out := os.Stdout
	os.Stdout = os.Stderr // for anything that prints
	logflags.Setup(false, "", "")
	// An agent can't click to open a value, so show more levels, and fewer elements of each.
	delve.DefaultLoadConfig.MaxVariableRecurse = 3
	delve.DefaultLoadConfig.MaxArrayValues = 20

	ours, theirs := net.Pipe()
	gone := make(chan struct{})
	server := delve.NewServer(&service.Config{
		DisconnectChan: gone,
		Debugger:       debugger.Config{Backend: "default", Foreground: true, CheckGoVersion: false},
	})
	server.RunWithClient(theirs)

	dir, err := os.MkdirTemp("", "semadex-debug-")
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	p := &proxy{out: out, delve: ours, dir: dir, asked: make(map[int]*dap.EvaluateRequest)}
	done := make(chan struct{})
	go func() {
		p.answers()
		close(done)
	}()
	go p.requests(os.Stdin)
	<-gone
	server.Stop() // ends the program
	<-done
	os.RemoveAll(dir)
}

// A proxy sits between the client and Delve.
type proxy struct {
	mu    sync.Mutex // for out and asked
	asked map[int]*dap.EvaluateRequest
	out   *os.File
	delve net.Conn
	dir   string // for what it builds
}

// requests passes on what the client asks. `launch` is translated.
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
		if json.Unmarshal(m, &request) == nil && request.Command == "launch" {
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
		if dap.WriteBaseMessage(p.delve, m) != nil {
			return
		}
	}
	p.delve.Close()
}

func event(name string) dap.Event {
	return dap.Event{ProtocolMessage: dap.ProtocolMessage{Type: "event"}, Event: name}
}

func (p *proxy) tell(m dap.Message) {
	p.mu.Lock()
	defer p.mu.Unlock()
	dap.WriteProtocolMessage(p.out, m)
}

// refuse answers a launch that failed, and ends the session.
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
	p.mu.Unlock()
	switch {
	case !head.Success:
		var failed dap.ErrorResponse
		if json.Unmarshal(m, &failed) != nil || failed.Body.Error == nil {
			return m
		}
		// Delve runs functions only when told so.
		if question != nil && strings.Contains(failed.Body.Error.Format, "without using 'call'") {
			question.Arguments.Expression = "call " + question.Arguments.Expression
			if again, err := json.Marshal(question); err == nil {
				go dap.WriteBaseMessage(p.delve, again)
				return nil
			}
		}
		_, detail, _ := strings.Cut(failed.Body.Error.Format, ": ")
		if detail != "" {
			failed.Message += ": " + detail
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
		m, _ = json.Marshal(answer)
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
