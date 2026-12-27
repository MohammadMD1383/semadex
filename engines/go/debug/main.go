// Semadex-go-debug is Delve as semadex wants it: a debug adapter on stdin and stdout that takes the
// command a person would type, such as `go test ./store -run TestGet`, builds it for debugging and
// runs it under the debugger. It also attaches to a program that runs already.
package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"go/ast"
	"go/format"
	"go/parser"
	"go/token"
	"net"
	"os"
	"regexp"
	"slices"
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
	p := &proxy{out: out, delve: near, dir: dir, asked: make(map[int]*askedEval), frames: make(map[int]string), pauses: make(map[int]bool),
		questions: make(map[int]chan []byte), setting: make(map[int][]string), conditions: make(map[int]*condition)}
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

type askedEval struct {
	req       *dap.EvaluateRequest
	qualified bool // whether unqualified types were already prefixed with the frame's package
}

// A proxy sits between the client and Delve.
type proxy struct {
	mu        sync.Mutex // for out, asked, frames and pauses
	asked     map[int]*askedEval
	frames    map[int]string // frame id -> package name from stackTrace
	optimized bool           // whether the function looked at last is
	pauses    map[int]bool   // not answered yet
	out       *os.File
	writes    sync.Mutex // for delve
	delve     net.Conn
	dir       string // for what it builds

	core       bool                // it looks at a crash
	questions  map[int]chan []byte // of ours, by request
	setting    map[int][]string    // conditions of breakpoints that Delve has not confirmed yet, by request
	conditions map[int]*condition  // of breakpoints, by their number
}

type condition struct {
	text   string
	line   int
	failed bool // it could not be evaluated, and has not stopped the program since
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
			p.mu.Lock()
			p.core = config["mode"] == "core"
			p.mu.Unlock()
			request.Arguments, _ = json.Marshal(config)
			m, _ = json.Marshal(request)
		}
		var points dap.SetBreakpointsRequest
		if request.Command == "setBreakpoints" && json.Unmarshal(m, &points) == nil {
			var texts []string
			for _, b := range points.Arguments.Breakpoints {
				texts = append(texts, b.Condition)
			}
			p.mu.Lock()
			p.setting[points.Seq] = texts
			p.mu.Unlock()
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
			p.asked[question.Seq] = &askedEval{req: &question}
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

// query asks Delve something, and must not be called by answers.
func (p *proxy) query(command string, arguments, body any) bool {
	p.mu.Lock()
	seq := ours - 1 - len(p.questions)
	answer := make(chan []byte, 1)
	p.questions[seq] = answer
	p.mu.Unlock()
	m, err := json.Marshal(map[string]any{"seq": seq, "type": "request", "command": command, "arguments": arguments})
	if err != nil || p.pass(m) != nil {
		return false
	}
	select {
	case m = <-answer:
	case <-time.After(20 * time.Second):
		return false
	}
	r := struct {
		Success bool `json:"success"`
		Body    any  `json:"body"`
	}{Body: body}
	return json.Unmarshal(m, &r) == nil && r.Success
}

// crashed passes on that Delve has read a core file, with the goroutine that crashed. Delve takes that of
// any thread, and at the end of a program each of them is stopped in turn.
func (p *proxy) crashed(m []byte) {
	var stop dap.StoppedEvent
	var threads dap.ThreadsResponseBody
	if json.Unmarshal(m, &stop) == nil && p.query("threads", nil, &threads) {
		for i, t := range threads.Threads {
			var stack dap.StackTraceResponseBody
			if i == 1000 {
				break
			}
			if !p.query("stackTrace", map[string]any{"threadId": t.Id, "levels": 60}, &stack) {
				continue
			}
			at := slices.IndexFunc(stack.StackFrames, func(f dap.StackFrame) bool {
				return f.Name == "runtime.gopanic" || f.Name == "runtime.throw" || f.Name == "runtime.fatal"
			})
			if at < 0 || !slices.ContainsFunc(stack.StackFrames[:at], func(f dap.StackFrame) bool { return strings.HasPrefix(f.Name, "runtime.fatal") }) {
				continue // it recovered, or still ran deferred calls
			}
			stop.Body.ThreadId, stop.Body.Reason, stop.Body.Text = t.Id, "exception", "a panic, of which the value is not in the file"
			var value dap.EvaluateResponseBody
			name := map[bool]string{true: "e", false: "s"}[stack.StackFrames[at].Name == "runtime.gopanic"]
			if p.query("evaluate", map[string]any{"expression": name, "frameId": stack.StackFrames[at].Id, "context": "variables"}, &value) && !strings.Contains(value.Result, "unreadable") {
				stop.Body.Text = value.Result
			}
			break
		}
		if changed, err := json.Marshal(stop); err == nil {
			m = changed
		}
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	p.core = false
	dap.WriteBaseMessage(p.out, m)
}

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
		if question != nil && !strings.HasPrefix(question.req.Arguments.Expression, "call ") && strings.Contains(failed.Body.Error.Format, "without using 'call'") {
			question.req.Arguments.Expression = "call " + question.req.Arguments.Expression
			if again, err := json.Marshal(question.req); err == nil {
				p.mu.Lock()
				p.asked[question.req.Seq] = question
				p.mu.Unlock()
				go p.pass(again)
				return nil
			}
		}
		// Delve wants types prefixed with their package (`main.Sq`), whereas the code writes `Sq`.
		if question != nil && !question.qualified && strings.Contains(failed.Body.Error.Format, "no type entry found") {
			p.mu.Lock()
			pkg := p.frames[question.req.Arguments.FrameId]
			p.mu.Unlock()
			if expr, ok := qualifyTypes(question.req.Arguments.Expression, pkg); ok {
				question.req.Arguments.Expression = expr
				question.qualified = true
				if again, err := json.Marshal(question.req); err == nil {
					p.mu.Lock()
					p.asked[question.req.Seq] = question
					p.mu.Unlock()
					go p.pass(again)
					return nil
				}
			}
		}
		_, detail, _ := strings.Cut(failed.Body.Error.Format, ": ")
		if detail != "" {
			detail = strings.TrimSuffix(detail, ", use 'types' for a list of valid types")
			failed.Message += ": " + detail
			if question != nil {
				p.mu.Lock()
				failed.Message += hint(detail, question.req.Arguments.Expression, p.optimized)
				p.mu.Unlock()
			}
			m, _ = json.Marshal(failed)
		}
	case head.Command == "setBreakpoints":
		var set dap.SetBreakpointsResponse
		p.mu.Lock()
		texts := p.setting[head.RequestSeq]
		delete(p.setting, head.RequestSeq)
		if json.Unmarshal(m, &set) == nil && len(set.Body.Breakpoints) == len(texts) {
			for i, b := range set.Body.Breakpoints {
				if texts[i] != "" {
					p.conditions[b.Id] = &condition{text: texts[i], line: b.Line}
				}
			}
		}
		p.mu.Unlock()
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
			p.mu.Lock()
			for _, f := range stack.Body.StackFrames {
				if pkg, _, ok := strings.Cut(f.Name, "."); ok && token.IsIdentifier(pkg) {
					p.frames[f.Id] = pkg
				}
			}
			p.mu.Unlock()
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

var predeclaredTypes = map[string]bool{
	"any": true, "bool": true, "byte": true, "comparable": true,
	"complex64": true, "complex128": true, "error": true,
	"float32": true, "float64": true,
	"int": true, "int8": true, "int16": true, "int32": true, "int64": true,
	"rune": true, "string": true,
	"uint": true, "uint8": true, "uint16": true, "uint32": true, "uint64": true, "uintptr": true,
}

// qualifyTypes prefixes unqualified non-predeclared types in type positions of expression with pkg.
func qualifyTypes(expression, pkg string) (string, bool) {
	if pkg == "" {
		return expression, false
	}
	raw, hasCall := strings.CutPrefix(expression, "call ")
	node, err := parser.ParseExpr(raw)
	if err != nil {
		return expression, false
	}
	changed := false
	ast.Inspect(node, func(n ast.Node) bool {
		switch e := n.(type) {
		case *ast.TypeAssertExpr:
			if e.Type != nil {
				// Delve accepts `.(data)` as a special assertion to unwrap an interface.
				if id, ok := e.Type.(*ast.Ident); !ok || id.Name != "data" {
					e.Type = qualifyType(e.Type, pkg, &changed)
				}
			}
		case *ast.CompositeLit:
			if e.Type != nil {
				e.Type = qualifyType(e.Type, pkg, &changed)
			}
		case *ast.CallExpr:
			if isExplicitType(e.Fun) {
				e.Fun = qualifyType(e.Fun, pkg, &changed)
			}
		}
		return true
	})
	if !changed {
		return expression, false
	}
	var out bytes.Buffer
	if format.Node(&out, token.NewFileSet(), node) != nil {
		return expression, false
	}
	if hasCall {
		return "call " + out.String(), true
	}
	return out.String(), true
}

func isExplicitType(e ast.Expr) bool {
	for {
		switch t := e.(type) {
		case *ast.ParenExpr:
			e = t.X
		case *ast.StarExpr, *ast.ArrayType, *ast.MapType, *ast.ChanType, *ast.FuncType, *ast.StructType, *ast.InterfaceType:
			return true
		default:
			return false
		}
	}
}

func qualifyType(t ast.Expr, pkg string, changed *bool) ast.Expr {
	switch e := t.(type) {
	case *ast.Ident:
		if !predeclaredTypes[e.Name] {
			*changed = true
			return &ast.SelectorExpr{X: ast.NewIdent(pkg), Sel: e}
		}
	case *ast.StarExpr:
		e.X = qualifyType(e.X, pkg, changed)
	case *ast.ParenExpr:
		e.X = qualifyType(e.X, pkg, changed)
	case *ast.ArrayType:
		e.Elt = qualifyType(e.Elt, pkg, changed)
	case *ast.MapType:
		e.Key = qualifyType(e.Key, pkg, changed)
		e.Value = qualifyType(e.Value, pkg, changed)
	case *ast.ChanType:
		e.Value = qualifyType(e.Value, pkg, changed)
	case *ast.IndexExpr:
		e.X = qualifyType(e.X, pkg, changed)
		e.Index = qualifyType(e.Index, pkg, changed)
	case *ast.IndexListExpr:
		e.X = qualifyType(e.X, pkg, changed)
		for i := range e.Indices {
			e.Indices[i] = qualifyType(e.Indices[i], pkg, changed)
		}
	case *ast.FuncType:
		qualifyFields(e.Params, pkg, changed)
		qualifyFields(e.Results, pkg, changed)
	}
	return t
}

func qualifyFields(list *ast.FieldList, pkg string, changed *bool) {
	if list == nil {
		return
	}
	for _, f := range list.List {
		f.Type = qualifyType(f.Type, pkg, changed)
	}
}

// missingFunction reports whether detail complains about a function or method called by expression.
func missingFunction(detail, expression string) bool {
	raw := strings.TrimPrefix(expression, "call ")
	node, err := parser.ParseExpr(raw)
	if strings.Contains(detail, "could not find symbol") || strings.Contains(detail, "has no function") {
		if err != nil {
			return called.MatchString(expression)
		}
		found := false
		ast.Inspect(node, func(n ast.Node) bool {
			if _, ok := n.(*ast.CallExpr); ok {
				found = true
			}
			return !found
		})
		return found
	}
	_, rest, ok := strings.Cut(detail, " has no member ")
	if !ok || err != nil {
		return false
	}
	fields := strings.Fields(rest)
	if len(fields) == 0 {
		return false
	}
	member := fields[0]
	found := false
	ast.Inspect(node, func(n ast.Node) bool {
		c, ok := n.(*ast.CallExpr)
		if !ok {
			return !found
		}
		fun := c.Fun
		for {
			switch f := fun.(type) {
			case *ast.ParenExpr:
				fun = f.X
			case *ast.IndexExpr:
				fun = f.X
			case *ast.IndexListExpr:
				fun = f.X
			case *ast.SelectorExpr:
				if f.Sel.Name == member {
					found = true
				}
				return !found
			default:
				return !found
			}
		}
	})
	return found
}

// hint says why Delve could not evaluate an expression, and what can be done.
func hint(detail, expression string, optimized bool) string {
	switch {
	case strings.Contains(detail, "escaping pointer"):
		return "; the function may keep that pointer, which only values on the heap allow, such as one that the program made with & or new and passed on"
	case optimized && (strings.Contains(detail, "is not a function") || strings.Contains(detail, "optimized function") || strings.Contains(detail, "could not find symbol")):
		return "; the program is optimized, so it may only be missing here: build it with " + allValues
	case missingFunction(detail, expression):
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

var unknownName = regexp.MustCompile(`could not find symbol value for (\w+)|could not find symbol (\w+)`)

// stopped says whether a stop is only there because a condition could not be evaluated, as its names
// are not known yet or a pointer is nil. That counts as not fulfilled, and the program goes on.
func (p *proxy) stopped(m []byte) (skip bool) {
	var stop dap.StoppedEvent
	if json.Unmarshal(m, &stop) != nil {
		return false
	}
	changed := func(id int, c *condition, message string) {
		c.failed = message != ""
		p.tell(&dap.BreakpointEvent{Event: event("breakpoint"), Body: dap.BreakpointEventBody{Reason: "changed", Breakpoint: dap.Breakpoint{Id: id, Verified: true, Line: c.line, Message: message}}})
	}
	for _, id := range stop.Body.HitBreakpointIds {
		if c := p.conditionOf(id); c != nil && c.failed {
			changed(id, c, "")
		}
	}
	why, ok := strings.CutPrefix(stop.Body.Text, "error evaluating expression: ")
	if !ok || stop.Body.Reason != "exception" {
		return false
	}
	p.mu.Lock()
	of := make(map[int]*condition)
	for id, c := range p.conditions {
		if name := unknownName.FindStringSubmatch(why); len(p.conditions) == 1 || name != nil && strings.Contains(c.text, name[1]+name[2]) {
			of[id] = c
		}
	}
	p.mu.Unlock()
	for id, c := range of {
		if !c.failed {
			message := "the condition could not be evaluated at least once, which counts as not fulfilled: " + why
			if unknownName.MatchString(why) {
				message += ". Is the name only declared on this line? Then take the next one"
			}
			changed(id, c, message)
		}
	}
	on := &dap.ContinueRequest{Request: dap.Request{ProtocolMessage: dap.ProtocolMessage{Seq: ours, Type: "request"}, Command: "continue"}, Arguments: dap.ContinueArguments{ThreadId: stop.Body.ThreadId}}
	next, err := json.Marshal(on)
	if err != nil {
		return false
	}
	go p.pass(next)
	return true
}

func (p *proxy) conditionOf(id int) *condition {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.conditions[id]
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
		if event.Event.Event == "stopped" {
			p.mu.Lock()
			core := p.core
			p.mu.Unlock()
			if core {
				go p.crashed(m)
				continue
			}
			if p.stopped(m) {
				continue
			}
			p.mu.Lock()
			clear(p.frames)
			p.mu.Unlock()
		}
		var head dap.Response
		if json.Unmarshal(m, &head) == nil && head.Type == "response" {
			p.mu.Lock()
			answer := p.questions[head.RequestSeq]
			p.mu.Unlock()
			if answer != nil {
				answer <- m
				continue
			}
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
