package main

import (
	"bufio"
	"bytes"
	"context"
	"crypto/rand"
	_ "embed"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"
	"unicode"
)

//go:embed LICENSE.txt
var licenseText string

// --- Constants ---

// clientUserAgent uniquely identifies this client to endpoints.
const clientUserAgent = "crlfe-swing/0.1 (+https://github.com/crlfe/swing)"

// maxFileSize is the size guard enforced by readTextFile, so it applies to
// every tool that loads a file: read_file, read_block, grep_files and
// write_block alike.
const maxFileSize = 1 * 1024 * 1024 // 1MB

// maxReadBytes caps the content returned by read_file / read_block before
// truncation. The budget is in bytes rather than lines because token cost
// tracks bytes, not lines: a 300KB single-line minified file is unusable no
// matter how few lines it has, while 2000 short lines are cheap.
const maxReadBytes = 32 * 1024

// grep_files limits: cap matches per file and overall to avoid flooding context.
// maxGrepLineBytes caps each matched line too: a minified file is a single
// huge line, so counting matches alone is not enough to bound the result.
const maxGrepMatchesPerFile = 10
const maxGrepMatchesTotal = 50
const maxGrepLineBytes = 500

// maxFindResults caps find_files output: a broad pattern over a large tree
// would otherwise flood the transcript with paths.
const maxFindResults = 200

// maxWalkErrors caps how many per-entry filepath.WalkDir errors walkFiles
// prints before the remainder are summarized in a single suppressed-count
// line. find_files and grep_files share this behavior because both traverse
// through walkFiles.
const maxWalkErrors = 4

// printMode identifies the kind of streaming output being rendered.
type printMode int

const (
	modeNone      printMode = iota // no output yet
	modeReasoning                  // reasoning text (dimmed)
	modeContent                    // content text (plain)
)

// --- OpenAI API Types ---

type Message struct {
	Role             string     `json:"role"`
	Content          string     `json:"content"`
	Reasoning        string     `json:"reasoning,omitempty"`
	ReasoningContent string     `json:"reasoning_content,omitempty"`
	ToolCallID       string     `json:"tool_call_id,omitempty"`
	ToolCalls        []ToolCall `json:"tool_calls,omitempty"`
}

type ToolCall struct {
	Index    *int             `json:"index,omitempty"`
	ID       string           `json:"id,omitempty"`
	Type     string           `json:"type,omitempty"`
	Function ToolCallFunction `json:"function"`
}

type ToolCallFunction struct {
	Name      string `json:"name"`
	Arguments string `json:"arguments"`
}

type Tool struct {
	Type     string      `json:"type"`
	Function FunctionDef `json:"function"`
}

type FunctionDef struct {
	Name        string `json:"name"`
	Description string `json:"description"`
	Parameters  any    `json:"parameters"`
}

type ChatRequest struct {
	Model           string    `json:"model"`
	Messages        []Message `json:"messages"`
	Tools           []Tool    `json:"tools,omitempty"`
	Stream          bool      `json:"stream"`
	ReasoningEffort string    `json:"reasoning_effort,omitempty"`
}

type ChatStreamError struct {
	Message string `json:"message"`
	Type    string `json:"type"`
	Code    any    `json:"code"`
}

type ChatStreamChunk struct {
	Error   *ChatStreamError `json:"error"`
	Choices []struct {
		Delta struct {
			Content          string     `json:"content"`
			Reasoning        string     `json:"reasoning"`
			ReasoningContent string     `json:"reasoning_content"`
			ToolCalls        []ToolCall `json:"tool_calls"`
		} `json:"delta"`
	} `json:"choices"`
}

// --- Tool System ---

type JSObject map[string]any
type ToolHandler func(argsJSON string) (string, error)

type ToolRegistration struct {
	Name        string
	Description string
	Parameters  JSObject
	IsWrite     bool
	Handler     ToolHandler
}

var toolList = []ToolRegistration{
	{
		Name:        "read_file",
		Description: "Read file contents. Optionally restrict to a range of lines with start_line/end_line (1-based). Results are capped by a byte limit; if the file (or the requested range) exceeds it, the result is truncated at a line boundary and a notice is appended giving the line number to continue from.",
		Parameters: JSObject{
			"type": "object",
			"properties": JSObject{
				"path":       JSObject{"type": "string"},
				"start_line": JSObject{"type": "integer", "description": "1-based start line (defaults to 1)"},
				"end_line":   JSObject{"type": "integer", "description": "1-based end line (defaults to end of file)"},
			},
			"required": []string{"path"},
		},
		IsWrite: false,
		Handler: handleReadFile,
	},
	{
		Name:        "read_block",
		Description: "Read a specific function or block of code. Use this to inspect a small part of a file before editing it. It finds the line containing the query and reads all subsequent lines that are more deeply indented, stopping before the line where indentation returns to the starting level. The query must match exactly one location (it errors if it matches more than once); include enough context to make it unique. The result is a range of complete lines, capped by a byte limit; only the matched line itself may be cut mid-line when it alone exceeds the limit. Optional: start_line and end_line to constrain search.",
		Parameters: JSObject{
			"type": "object",
			"properties": JSObject{
				"path":       JSObject{"type": "string"},
				"query":      JSObject{"type": "string"},
				"start_line": JSObject{"type": "integer", "description": "1-based start line for search"},
				"end_line":   JSObject{"type": "integer", "description": "1-based end line for search"},
			},
			"required": []string{"path", "query"},
		},
		IsWrite: false,
		Handler: handleReadBlock,
	},
	{
		Name:        "list_dir",
		Description: "List directory files. Each entry is shown with its size (e.g. 'main.go 12.3K'); directories are shown without a size. Files too large to return in a single read_file call are flagged, which is the signal to use grep_files or read_file with line ranges instead of a bulk read.",
		Parameters: JSObject{
			"type": "object",
			"properties": JSObject{
				"path": JSObject{"type": "string"},
			},
			"required": []string{"path"},
		},
		IsWrite: false,
		Handler: handleListDir,
	},
	{
		Name:        "find_files",
		Description: "Search for files whose names match a glob pattern. Results are shown with size (e.g. 'cmd/main.go 12.3K'); files too large to return in a single read_file call are flagged.",
		Parameters: JSObject{
			"type": "object",
			"properties": JSObject{
				"path":    JSObject{"type": "string", "description": "Root directory to start search"},
				"pattern": JSObject{"type": "string", "description": "Glob pattern (e.g. *.go)"},
			},
			"required": []string{"path", "pattern"},
		},
		IsWrite: false,
		Handler: handleFindFiles,
	},
	{
		Name:        "grep_files",
		Description: "Search for lines containing a specified string. Returns matching lines as 'file:line: content'. Per-file and total match limits apply; suppressed matches are noted.",
		Parameters: JSObject{
			"type": "object",
			"properties": JSObject{
				"path":  JSObject{"type": "string", "description": "Root directory to start search"},
				"query": JSObject{"type": "string", "description": "String to search for in file contents"},
			},
			"required": []string{"path", "query"},
		},
		IsWrite: false,
		Handler: handleGrepFiles,
	},
	{
		Name:        "write_block",
		Description: "Surgically replace a specific block of text in a file. This is the preferred way to edit existing files. You must provide the exact text of the block to be replaced (old_block) and the new text (new_block). The text must match exactly one location; include enough surrounding lines to make it unique. The match and the replacement are always aligned to complete lines: old_block identifies the whole lines it covers and new_block replaces exactly those lines. Optional: start_line and end_line to constrain search.",
		Parameters: JSObject{
			"type": "object",
			"properties": JSObject{
				"path":       JSObject{"type": "string"},
				"old_block":  JSObject{"type": "string", "description": "The exact text to be replaced"},
				"new_block":  JSObject{"type": "string", "description": "The replacement text"},
				"start_line": JSObject{"type": "integer", "description": "1-based start line for search"},
				"end_line":   JSObject{"type": "integer", "description": "1-based end line for search"},
			},
			"required": []string{"path", "old_block", "new_block"},
		},
		IsWrite: true,
		Handler: handleWriteBlock,
	},
	{
		Name:        "write_file",
		Description: "Create a new file or completely overwrite an existing one. Use this only for new files or total rewrites.",
		Parameters: JSObject{
			"type": "object",
			"properties": JSObject{
				"path":    JSObject{"type": "string"},
				"content": JSObject{"type": "string"},
			},
			"required": []string{"path", "content"},
		},
		IsWrite: true,
		Handler: handleWriteFile,
	},
	{
		Name:        "create_dir",
		Description: "Create a new directory",
		Parameters: JSObject{
			"type": "object",
			"properties": JSObject{
				"path": JSObject{"type": "string"},
			},
			"required": []string{"path"},
		},
		IsWrite: true,
		Handler: handleCreateDir,
	},
	{
		Name:        "delete_file",
		Description: "Delete a file (errors if the path is a directory)",
		Parameters: JSObject{
			"type": "object",
			"properties": JSObject{
				"path": JSObject{"type": "string"},
			},
			"required": []string{"path"},
		},
		IsWrite: true,
		Handler: handleDeleteFile,
	},
	{
		Name:        "delete_dir",
		Description: "Delete an empty directory (errors if not empty)",
		Parameters: JSObject{
			"type": "object",
			"properties": JSObject{
				"path": JSObject{"type": "string"},
			},
			"required": []string{"path"},
		},
		IsWrite: true,
		Handler: handleDeleteDir,
	},
}

var toolRegistry map[string]ToolRegistration

// toolSchemas is the wire form of toolList sent with every request. Built once
// alongside the registry so the per-turn request path does not rebuild it.
var toolSchemas []Tool

func init() {
	toolRegistry = make(map[string]ToolRegistration, len(toolList))
	toolSchemas = make([]Tool, 0, len(toolList))
	for _, reg := range toolList {
		if _, exists := toolRegistry[reg.Name]; exists {
			panic("duplicate tool name: " + reg.Name)
		}
		toolRegistry[reg.Name] = reg
		toolSchemas = append(toolSchemas, Tool{
			Type: "function",
			Function: FunctionDef{
				Name:        reg.Name,
				Description: reg.Description,
				Parameters:  reg.Parameters,
			},
		})
	}
}

// --- Tool Argument Types ---

type WriteFileArgs struct {
	Path    string `json:"path"`
	Content string `json:"content"`
}

type WriteBlockArgs struct {
	Path      string `json:"path"`
	OldBlock  string `json:"old_block"`
	NewBlock  string `json:"new_block"`
	StartLine int    `json:"start_line,omitempty"`
	EndLine   int    `json:"end_line,omitempty"`
}

type FindFilesArgs struct {
	Path    string `json:"path"`
	Pattern string `json:"pattern"`
}

type GrepFilesArgs struct {
	Path  string `json:"path"`
	Query string `json:"query"`
}

type ReadBlockArgs struct {
	Path      string `json:"path"`
	Query     string `json:"query"`
	StartLine int    `json:"start_line,omitempty"`
	EndLine   int    `json:"end_line,omitempty"`
}

type ReadFileArgs struct {
	Path      string `json:"path"`
	StartLine int    `json:"start_line,omitempty"`
	EndLine   int    `json:"end_line,omitempty"`
}

type PathArgs struct {
	Path string `json:"path"`
}

type Config struct {
	BaseURL         string
	APIKey          string
	Model           string
	ReasoningEffort string
	LogDir          string
	SessionID       string
}

// newSessionID returns a stable identifier for this conversation. This is
// sometimes supported by endpoints to improve routing and caching behaviors.
func newSessionID() string {
	var b [16]byte
	if _, err := rand.Read(b[:]); err != nil {
		return fmt.Sprintf("bootstrap-%d", time.Now().UnixNano())
	}
	return fmt.Sprintf("%x", b)
}

// isDomainOrSubdomain tests whether url's host is within the domain.
func isDomainOrSubdomain(baseURL, domain string) bool {
	u, err := url.Parse(baseURL)
	if err != nil {
		return false
	}
	host := strings.ToLower(u.Hostname())
	domain = strings.ToLower(domain)
	return host == domain || strings.HasSuffix(host, "."+domain)
}

// No client timeout: a streamed turn can stay open for minutes, and the
// per-turn context is what actually bounds a request.
var httpClient = &http.Client{}

func sanitizeForTerminal(s string) string {
	return strings.Map(func(r rune) rune {
		if unicode.IsPrint(r) || r == '\n' || r == '\t' || r == '\r' {
			return r
		}
		return -1
	}, s)
}

// sessionLog writes the session transcript to a log file in addition to the
// terminal. Reasoning is wrapped in <think>/</think> lines so it can be copied
// out cleanly; content and other terminal output are written plain. The writer
// keeps its own line-position state so the tags always land on their own lines,
// independent of the terminal's blank-line separators. This state is the log's
// mirror of the terminal's lastMode/lastChar, not extra bookkeeping: inThink
// tracks "currently reasoning" and atLineStart tracks "last char was a newline".
type sessionLog struct {
	f           *os.File
	w           *bufio.Writer
	atLineStart bool
	inThink     bool
}

// newSessionLog creates <dir>/<startTime>.log, making dir if needed. The
// starting time is captured by the caller so the name reflects when the tool
// began, not when the first write happened.
func newSessionLog(dir string, startTime time.Time) (*sessionLog, error) {
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return nil, err
	}
	name := filepath.Join(dir, startTime.Format("2006-01-02T15:04:05")+".log")
	f, err := os.Create(name)
	if err != nil {
		return nil, err
	}
	// A fresh file begins at a line boundary.
	return &sessionLog{f: f, w: bufio.NewWriter(f), atLineStart: true}, nil
}

// ensureNewline starts a new line if the previous write left one open, so the
// next thing written (a tag or a line) never shares a line with earlier text.
func (l *sessionLog) ensureNewline() {
	if !l.atLineStart {
		l.w.WriteByte('\n')
		l.atLineStart = true
	}
}

// writeText appends already-sanitized text verbatim and updates line position.
func (l *sessionLog) writeText(text string) {
	if text == "" {
		return
	}
	l.w.WriteString(text)
	l.atLineStart = strings.HasSuffix(text, "\n")
}

// writeReasoning appends reasoning, opening a <think> block if none is open.
func (l *sessionLog) writeReasoning(text string) {
	if text == "" {
		return
	}
	if !l.inThink {
		l.ensureNewline()
		l.w.WriteString("\n<think>\n")
		l.inThink = true
		l.atLineStart = true
	}
	l.writeText(text)
}

// writeContent appends content, closing any open <think> block first so the
// closing tag sits on its own line.
func (l *sessionLog) writeContent(text string) {
	if text == "" {
		return
	}
	l.closeThink()
	l.writeText(text)
}

// logPlain writes a standalone line (header, prompt, error) outside any think
// block, closing an open block first so tags never swallow it.
func (l *sessionLog) logPlain(text string) {
	l.closeThink()
	l.ensureNewline()
	l.w.WriteString(text)
	l.atLineStart = strings.HasSuffix(text, "\n")
}

// closeThink ends an open <think> block, putting </think> on its own line. It
// is idempotent, so the end-of-turn close and a content transition never
// double-close.
func (l *sessionLog) closeThink() {
	if !l.inThink {
		return
	}
	l.ensureNewline()
	l.w.WriteString("</think>\n\n")
	l.inThink = false
	l.atLineStart = true
}

// flush pushes buffered text to disk without closing the file.
func (l *sessionLog) flush() {
	l.w.Flush()
}

// Close flushes remaining text and closes the file.
func (l *sessionLog) Close() {
	l.ensureNewline()
	l.w.Flush()
	l.f.Close()
}

// activeLog is the session log for the current run, or nil when -l/--log was
// not given. Tool handlers reach it through logToolCall, which has no logger
// threaded through it, so it lives at package scope. main sets it once.
var activeLog *sessionLog

// getRangeString renders the tool-facing range annotation for a log line.
// Unset bounds (0) render as "start"/"end" so every case shares one format.
func getRangeString(startLine, endLine int) string {
	if startLine <= 0 && endLine <= 0 {
		return ""
	}
	start, end := "start", "end"
	if startLine > 0 {
		start = strconv.Itoa(startLine)
	}
	if endLine > 0 {
		end = strconv.Itoa(endLine)
	}
	return fmt.Sprintf(" (lines %s-%s)", start, end)
}

// --- Text File Line Access Helper ---

// textFile provides line-based access to a text file using only a byte-offset
// table, so callers can move between 1-based line numbers and byte positions
// in the raw content without materializing a separate slice of line strings.
//
// Line splitting follows the convention used throughout this file: lines are
// delimited by a single '\n'. A file ending in a newline therefore yields a
// final empty line, and total() includes it. This matches strings.Split(content,
// "\n") and preserves the line-counting behavior of read_file / read_block /
// write_block.
//
// Note: '\r\n' (Windows) line endings are intentionally treated as part of the
// line text rather than as a line terminator; only '\n' splits lines.
type textFile struct {
	content string
	// offsets[i] is the byte index in content where line i (0-based) begins.
	// len(offsets) is the number of lines.
	offsets []int
}

// readTextFile reads a whole file (guarded by maxFileSize) and builds the
// offset table.
func readTextFile(path string) (*textFile, error) {
	info, err := os.Stat(path)
	if err != nil {
		return nil, err
	}
	if info.Size() > maxFileSize {
		return nil, fmt.Errorf("file is too large to process (%d bytes, max %d)", info.Size(), maxFileSize)
	}
	b, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	return newTextFile(string(b)), nil
}

// newTextFile builds the offset table from raw content. The offsets produced
// are equivalent to the boundaries implied by strings.Split(content, "\n").
func newTextFile(content string) *textFile {
	var offsets []int
	off := 0
	for {
		offsets = append(offsets, off)
		idx := strings.IndexByte(content[off:], '\n')
		if idx < 0 {
			break
		}
		off += idx + 1 // skip past the newline to the start of the next line
	}
	return &textFile{content: content, offsets: offsets}
}

// total returns the number of lines in the file, counting the empty final line
// that a trailing newline produces.
func (t *textFile) total() int { return len(t.offsets) }

// line returns the text of the 1-based line n, with its trailing newline
// stripped. Out-of-range n returns "". slice(n, n) already handles the last
// line, since endOffset returns len(content) there and there is no newline to
// strip.
func (t *textFile) line(n int) string {
	if n < 1 || n > t.total() {
		return ""
	}
	return strings.TrimSuffix(t.slice(n, n), "\n")
}

// normalizeRange turns the tool-facing (start, end) pair — where 0 means
// "unset" and a negative is rejected — into concrete 1-based inclusive bounds
// clamped to the file.
func (t *textFile) normalizeRange(start, end int) (int, int, error) {
	if start < 0 || end < 0 {
		return 0, 0, fmt.Errorf("start_line and end_line must be positive")
	}
	if start == 0 {
		start = 1
	}
	if end == 0 || end > t.total() {
		end = t.total()
	}
	if start > t.total() {
		return 0, 0, fmt.Errorf("start_line %d is beyond file length %d", start, t.total())
	}
	if end < start {
		return 0, 0, fmt.Errorf("end_line cannot be less than start_line")
	}
	return start, end, nil
}

// slice returns the text of lines [start..end] (1-based, inclusive) as a
// single subslice of the raw content. The newlines between the lines come
// along for free, and so does the newline that terminates line end when one is
// there — callers wanting the joined-lines form must strip it themselves.
func (t *textFile) slice(start, end int) string {
	return t.content[t.startOffset(start):t.endOffset(end)]
}

// startOffset returns the byte index where 1-based line n begins.
func (t *textFile) startOffset(n int) int {
	if n <= 1 {
		return 0
	}
	return t.offsets[n-1]
}

// endOffset returns the byte index just past the end of 1-based line n
// (i.e. the start of line n+1, or len(content) if n is the last line).
func (t *textFile) endOffset(n int) int {
	if n >= t.total() {
		return len(t.content)
	}
	return t.offsets[n]
}

// lineAt returns the 1-based line number that contains the byte offset off.
// offsets is sorted, so this is a binary search for the last line whose start
// offset is <= off. The newline that terminates a line belongs to that line,
// so an offset landing on a newline resolves to the line it ends.
func (t *textFile) lineAt(off int) int {
	idx, found := slices.BinarySearch(t.offsets, off)
	if !found {
		idx--
	}
	return idx + 1
}

// fitRange returns the largest end line e within [start..end] such that the
// text of lines [start..e] fits within maxBytes. endOffset is monotonic in n,
// so this is a binary search. It returns start when line start alone exceeds
// maxBytes; callers must handle that case by cutting mid-line.
func (t *textFile) fitRange(start, end, maxBytes int) int {
	lo, hi := start, end
	for lo < hi {
		mid := (lo + hi + 1) / 2
		if t.endOffset(mid)-t.startOffset(start) <= maxBytes {
			lo = mid
		} else {
			hi = mid - 1
		}
	}
	return lo
}

// matchLinesFor locates search within lines [startLine..endLine] and returns
// the parsed file together with the 1-based, inclusive range of COMPLETE lines
// that the match spans. The file is parsed once here so both callers work from
// the same offset table: write_block edits the span from startOffset(matchStart)
// to endOffset(matchEnd), which is why an edit never splits a line, while
// read_block starts at matchStart and walks forward line by line instead.
func matchLinesFor(path string, search string, startLine, endLine int) (tf *textFile, matchStart, matchEnd int, err error) {
	// An empty search would match at offset 0 everywhere, and the duplicate
	// check below would slice past the end of an empty search area. Neither
	// caller has a meaningful use for it.
	if search == "" {
		return nil, 0, 0, fmt.Errorf("the search string may not be empty")
	}

	tf, err = readTextFile(path)
	if err != nil {
		return nil, 0, 0, err
	}
	sContent := tf.content

	// Turn the tool-facing (start, end) pair into concrete 1-based bounds and
	// convert them to byte offsets delimiting the search area.
	start, end, err := tf.normalizeRange(startLine, endLine)
	if err != nil {
		return nil, 0, 0, err
	}
	searchStart := tf.startOffset(start)
	searchEnd := tf.endOffset(end)

	searchArea := sContent[searchStart:searchEnd]
	idx := strings.Index(searchArea, search)
	if idx == -1 {
		return nil, 0, 0, fmt.Errorf("search string not found in file (within lines %d-%d)", start, end)
	}

	if strings.Contains(searchArea[idx+1:], search) {
		return nil, 0, 0, fmt.Errorf("search string found multiple times in search area")
	}

	// Expand the raw byte match to the complete lines it touches: the line
	// holding its first byte through the line holding its last byte.
	absIdx := searchStart + idx
	matchStart = tf.lineAt(absIdx)
	matchEnd = tf.lineAt(absIdx + len(search) - 1)
	return tf, matchStart, matchEnd, nil
}

// resolvePath turns a tool-supplied path into an absolute path, and is the
// single gate enforcing what the system prompt promises: the model can reach
// files inside the working directory and nothing else — not paths above it,
// not hidden files or directories.
//
// Symlinks are resolved before the containment check so a link inside the
// working directory cannot stand in for a file outside it. A path that does
// not exist yet (the target of a new write_file) has nothing to resolve, so it
// is screened as written.
//
// Containment is tested on the path relative to the working directory: a
// leading ".." means it escaped, and a leading separator means Rel could not
// express it as relative at all. Each remaining component is then screened for
// a hidden name.
func resolvePath(path string) (string, error) {
	if path == "" {
		return "", fmt.Errorf("the 'path' argument may not be missing or empty")
	}

	cwd, err := os.Getwd()
	if err != nil {
		return "", fmt.Errorf("could not get current working directory: %v", err)
	}

	absPath, err := filepath.Abs(path)
	if err != nil {
		return "", fmt.Errorf("the 'path' argument is invalid: %v", err)
	}

	if realPath, err := filepath.EvalSymlinks(absPath); err == nil {
		absPath = realPath
	}

	rel, err := filepath.Rel(cwd, absPath)
	if err != nil || strings.HasPrefix(rel, "..") || strings.HasPrefix(rel, string(filepath.Separator)) {
		return "", fmt.Errorf("the 'path' argument is outside the working directory")
	}

	for comp := range strings.SplitSeq(rel, string(filepath.Separator)) {
		if comp != "" && comp != "." && strings.HasPrefix(comp, ".") {
			return "", fmt.Errorf("the 'path' argument includes a hidden file or directory; these are blocked for security reasons")
		}
	}

	return absPath, nil
}

func logToolCall(format string, args ...any) {
	msg := fmt.Sprintf(format, args...)
	fmt.Printf("\033[32m[Tool]\033[0m %s\n", msg)
	if activeLog != nil {
		activeLog.logPlain("[Tool] " + msg)
		activeLog.flush()
	}
}

// parseArgs decodes a tool's JSON arguments into its argument struct,
// rejecting unknown fields so a typo in a tool call surfaces as an argument
// error rather than a silently ignored field.
func parseArgs[T any](argsJSON string) (*T, error) {
	var args T
	// Some providers send "" rather than "{}" for a tool that takes no
	// arguments; decoding that fails with "EOF" and the call is lost.
	payload := strings.TrimSpace(argsJSON)
	if payload == "" {
		payload = "{}"
	}
	decoder := json.NewDecoder(strings.NewReader(payload))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&args); err != nil {
		return nil, fmt.Errorf("Argument error: %v", err)
	}
	return &args, nil
}

// pathArg handles the shared preamble of the path-only tools (list_dir,
// create_dir, delete_file, delete_dir): parse the payload, log the call with
// the raw path exactly as the model wrote it, then validate it. Logging before
// resolving keeps failed paths visible in the transcript.
func pathArg(argsJSON, toolName string) (string, error) {
	args, err := parseArgs[PathArgs](argsJSON)
	if err != nil {
		return "", err
	}
	logToolCall("%s %q", toolName, args.Path)
	return resolvePath(args.Path)
}

// fileMatch is a walkAndFilter hit: the path relative to the walk root plus
// the file size, taken from the DirEntry WalkDir already stat'd.
type fileMatch struct {
	rel  string
	size int64
}

// walkFiles walks root and calls visit for every regular file, skipping
// directories themselves and anything hidden (a hidden directory is skipped
// whole). It is the shared traversal behind find_files and grep_files, so both
// see the same set of files and report walk errors the same way.
//
// A per-entry error (an unreadable directory, a broken symlink) is reported to
// stderr up to maxWalkErrors times; the rest are summarized in a single
// suppressed-count line and the walk continues past it. An error from visit
// aborts the walk and is returned, as is a failure at the root itself; neither
// of today's callers produces one.
func walkFiles(root string, visit func(path string, d os.DirEntry) error) error {
	var errorCount int

	err := filepath.WalkDir(root, func(path string, d os.DirEntry, err error) error {
		if err != nil {
			errorCount++
			if errorCount <= maxWalkErrors {
				fmt.Fprintf(os.Stderr, "\033[31m[Walk Error]\033[0m %s: %v\n", path, err)
			}
			return nil
		}
		if strings.HasPrefix(d.Name(), ".") {
			if d.IsDir() {
				return filepath.SkipDir
			}
			return nil
		}
		if d.IsDir() {
			return nil
		}
		return visit(path, d)
	})

	if errorCount > maxWalkErrors {
		fmt.Fprintf(os.Stderr, "\033[31m[Walk Error]\033[0m Suppressed %d additional errors\n", errorCount-maxWalkErrors)
	}

	return err
}

// walkAndFilter collects the walkFiles hits for which filter reports a match,
// recording each one relative to root.
func walkAndFilter(root string, filter func(path string, d os.DirEntry) (bool, error)) ([]fileMatch, error) {
	var matches []fileMatch

	err := walkFiles(root, func(path string, d os.DirEntry) error {
		if matched, err := filter(path, d); err == nil && matched {
			rel, _ := filepath.Rel(root, path)
			var size int64
			if info, err := d.Info(); err == nil {
				size = info.Size()
			}
			matches = append(matches, fileMatch{rel: rel, size: size})
		}
		return nil
	})

	return matches, err
}

func handleReadFile(argsJSON string) (string, error) {
	args, err := parseArgs[ReadFileArgs](argsJSON)
	if err != nil {
		return "", err
	}

	rangeStr := getRangeString(args.StartLine, args.EndLine)
	logToolCall("read_file %q%s", args.Path, rangeStr)
	safePath, err := resolvePath(args.Path)
	if err != nil {
		return "", err
	}

	tf, err := readTextFile(safePath)
	if err != nil {
		return "", err
	}

	total := tf.total()

	start, end, err := tf.normalizeRange(args.StartLine, args.EndLine)
	if err != nil {
		return "", err
	}

	// Auto-truncate when the resulting range exceeds the byte budget. The cut
	// lands on a line boundary so the next call can resume at end+1.
	startOff := tf.startOffset(start)
	if tf.endOffset(start)-startOff > maxReadBytes {
		// Line `start` alone is larger than the budget (minified or generated
		// single-line files). There is no line boundary to cut on, so return a
		// byte prefix and point the caller at a search tool instead. The cut can
		// land inside a multi-byte rune, so strip any partial one at the end.
		prefix := strings.ToValidUTF8(tf.content[startOff:startOff+maxReadBytes], "")
		return prefix +
			fmt.Sprintf("\n[... line %d alone exceeds the %d byte limit; showing its first %d bytes. This file cannot be read line-by-line — use grep_files or read_block to locate content ...]", start, maxReadBytes, maxReadBytes), nil
	}

	truncated := false
	if fitted := tf.fitRange(start, end, maxReadBytes); fitted < end {
		end = fitted
		truncated = true
	}

	out := tf.slice(start, end)
	// slice keeps the newline that terminates line `end`; drop it when more
	// lines follow so a partial read does not end on a stray blank line.
	if end < total {
		out = strings.TrimSuffix(out, "\n")
	}

	if truncated {
		out += fmt.Sprintf("\n[... showing lines %d-%d of %d (%d byte limit); continue with start_line=%d ...]", start, end, total, maxReadBytes, end+1)
	} else if end < total {
		// The range ended because the caller asked for it, not because of the
		// byte budget; report the file size without attributing the cut to it.
		out += fmt.Sprintf("\n[... end of requested range; file has %d lines, continue with start_line=%d if needed ...]", total, end+1)
	}

	return out, nil
}

// indentOf returns the width of a line's leading run of spaces and tabs.
func indentOf(line string) int {
	return len(line) - len(strings.TrimLeft(line, " \t"))
}

func handleReadBlock(argsJSON string) (string, error) {
	args, err := parseArgs[ReadBlockArgs](argsJSON)
	if err != nil {
		return "", err
	}

	firstLineOfQuery := newTextFile(args.Query).line(1)

	rangeStr := getRangeString(args.StartLine, args.EndLine)
	logToolCall("read_block %q find %q%s", args.Path, firstLineOfQuery, rangeStr)
	safePath, err := resolvePath(args.Path)
	if err != nil {
		return "", err
	}

	tf, matchStart, _, err := matchLinesFor(safePath, args.Query, args.StartLine, args.EndLine)
	if err != nil {
		return "", err
	}

	// Walk the file line by line from the matched line using the offset table
	// built once by matchLinesFor. Every line we consider is a complete line,
	// so the returned block is whole lines — except when the matched line
	// alone exceeds the byte budget, which is cut on a rune boundary. A blank
	// line never ends a block: it is kept, and the scan continues to the next
	// non-blank line.
	var block []string
	var startIndent int
	blockBytes := 0
	truncated := false
	firstLineCut := false
	lastIncluded := matchStart

	for n := matchStart; n <= tf.total(); n++ {
		line := tf.line(n)
		if n == matchStart {
			startIndent = indentOf(line)
			if len(line) > maxReadBytes {
				// The matched line alone exceeds the budget (minified or
				// generated single-line files). There is no line boundary to
				// cut on, so return a rune-safe prefix of it.
				block = append(block, strings.ToValidUTF8(line[:maxReadBytes], ""))
				truncated = true
				firstLineCut = true
				break
			}
			block = append(block, line)
			blockBytes += len(line) + 1
			continue
		}
		// The indent test comes first: a dedented line ends the block on its
		// own, so it must not be reported as a byte-budget truncation merely
		// because it would also have overflowed the budget.
		if strings.TrimSpace(line) != "" && indentOf(line) <= startIndent {
			break
		}
		if blockBytes+len(line)+1 > maxReadBytes {
			truncated = true
			break
		}
		block = append(block, line)
		blockBytes += len(line) + 1
		lastIncluded = n
	}

	out := strings.Join(block, "\n")
	if truncated {
		if firstLineCut {
			out += fmt.Sprintf("\n[... line %d alone exceeds the %d byte limit; showing its first %d bytes ...]", matchStart, maxReadBytes, maxReadBytes)
		} else {
			out += fmt.Sprintf("\n[... block truncated at %d bytes after line %d; continue with read_file start_line=%d ...]", maxReadBytes, lastIncluded, lastIncluded+1)
		}
	}
	return out, nil
}

func handleWriteBlock(argsJSON string) (string, error) {
	args, err := parseArgs[WriteBlockArgs](argsJSON)
	if err != nil {
		return "", err
	}

	firstLine := newTextFile(args.OldBlock).line(1)

	rangeStr := getRangeString(args.StartLine, args.EndLine)
	logToolCall("write_block %q replace %q%s", args.Path, firstLine, rangeStr)

	safePath, err := resolvePath(args.Path)
	if err != nil {
		return "", err
	}

	tf, matchStart, matchEnd, err := matchLinesFor(safePath, args.OldBlock, args.StartLine, args.EndLine)
	if err != nil {
		return "", err
	}

	// Replace the COMPLETE lines the match spans. startOffset(matchStart) sits
	// just before the first matched line and endOffset(matchEnd) just after the
	// last, so before/after land on line boundaries and the edit never splits a
	// line. If the replaced region was newline-terminated, make sure the
	// replacement is too, so the following line stays separated.
	newBlock := args.NewBlock
	if strings.HasSuffix(tf.slice(matchStart, matchEnd), "\n") && !strings.HasSuffix(newBlock, "\n") {
		newBlock += "\n"
	}
	newContent := tf.content[:tf.startOffset(matchStart)] + newBlock + tf.content[tf.endOffset(matchEnd):]
	err = os.WriteFile(safePath, []byte(newContent), 0644)
	if err != nil {
		return "", err
	}
	return "Success", nil
}

func handleWriteFile(argsJSON string) (string, error) {
	args, err := parseArgs[WriteFileArgs](argsJSON)
	if err != nil {
		return "", err
	}

	logToolCall("write_file %q", args.Path)
	safePath, err := resolvePath(args.Path)
	if err != nil {
		return "", err
	}

	err = os.WriteFile(safePath, []byte(args.Content), 0644)
	if err != nil {
		return "", err
	}
	return "Success", nil
}

func handleListDir(argsJSON string) (string, error) {
	safePath, err := pathArg(argsJSON, "list_dir")
	if err != nil {
		return "", err
	}

	entries, err := os.ReadDir(safePath)
	if err != nil {
		return "", err
	}
	var names []string
	for _, e := range entries {
		if strings.HasPrefix(e.Name(), ".") {
			continue
		}
		name := e.Name()
		if e.IsDir() {
			names = append(names, name+"/")
			continue
		}
		// DirEntry.Info is served from the stat ReadDir already performed, so
		// reporting sizes costs no extra I/O.
		var size int64
		if info, err := e.Info(); err == nil {
			size = info.Size()
		}
		names = append(names, formatSizeLine(name, size))
	}
	return strings.Join(names, "\n"), nil
}

// formatSize renders a byte count in a form that requires no arithmetic to act
// on: 512B, 4.1K, 1.2M.
func formatSize(n int64) string {
	switch {
	case n < 1024:
		return fmt.Sprintf("%dB", n)
	case n < 1024*1024:
		return fmt.Sprintf("%.1fK", float64(n)/1024)
	default:
		return fmt.Sprintf("%.1fM", float64(n)/(1024*1024))
	}
}

// formatSizeLine renders "name  4.1K", flagging files that cannot come back in
// a single read_file call so the caller reaches for grep_files or a line range
// instead of a bulk read.
func formatSizeLine(name string, size int64) string {
	if size > maxReadBytes {
		return fmt.Sprintf("%s  %s  (large file, use grep_files or line ranges)", name, formatSize(size))
	}
	return fmt.Sprintf("%s  %s", name, formatSize(size))
}

func handleFindFiles(argsJSON string) (string, error) {
	args, err := parseArgs[FindFilesArgs](argsJSON)
	if err != nil {
		return "", err
	}

	logToolCall("find_files %q pattern %q", args.Path, args.Pattern)
	safePath, err := resolvePath(args.Path)
	if err != nil {
		return "", err
	}

	matches, err := walkAndFilter(safePath, func(path string, d os.DirEntry) (bool, error) {
		return filepath.Match(args.Pattern, d.Name())
	})
	if err != nil {
		return "", err
	}
	out := make([]string, 0, min(len(matches), maxFindResults))
	for i, m := range matches {
		if i >= maxFindResults {
			break
		}
		out = append(out, formatSizeLine(m.rel, m.size))
	}
	if len(matches) > maxFindResults {
		out = append(out, fmt.Sprintf("[... %d more matches suppressed (%d result limit); narrow the pattern or the search path ...]", len(matches)-maxFindResults, maxFindResults))
	}
	return strings.Join(out, "\n"), nil
}

// truncateLine cuts a matched line to maxGrepLineBytes on a rune boundary and
// reports how much was dropped, so one enormous line cannot dominate the
// result the way an uncapped match count would allow.
func truncateLine(line string) string {
	if len(line) <= maxGrepLineBytes {
		return line
	}
	kept := strings.ToValidUTF8(line[:maxGrepLineBytes], "")
	return fmt.Sprintf("%s [... line continues, %d more bytes ...]", kept, len(line)-len(kept))
}

// handleGrepFiles searches every readable text file under the path for a
// literal string, reporting hits as 'file:line: content'. The match counts are
// capped per file and overall (see maxGrepMatches*), and each reported line is
// capped by truncateLine, so a single enormous file cannot crowd out the rest
// of the tree.
func handleGrepFiles(argsJSON string) (string, error) {
	args, err := parseArgs[GrepFilesArgs](argsJSON)
	if err != nil {
		return "", err
	}

	logToolCall("grep_files %q query %q", args.Path, args.Query)
	safePath, err := resolvePath(args.Path)
	if err != nil {
		return "", err
	}

	var results []string
	totalMatches := 0
	totalSuppressed := 0

	walkErr := walkFiles(safePath, func(path string, _ os.DirEntry) error {
		// readTextFile enforces maxFileSize, so an oversized file errors here
		// and is skipped: a file too big to read is too big to grep line by
		// line. Checking the size separately first would just stat it twice.
		tf, err := readTextFile(path)
		if err != nil {
			return nil
		}

		rel, _ := filepath.Rel(safePath, path)

		fileMatches := 0
		fileSuppressed := 0
		for n := 1; n <= tf.total(); n++ {
			line := tf.line(n)
			if strings.Contains(line, args.Query) {
				if fileMatches >= maxGrepMatchesPerFile {
					fileSuppressed++
					continue
				}
				if totalMatches >= maxGrepMatchesTotal {
					totalSuppressed++
					continue
				}
				results = append(results, fmt.Sprintf("%s:%d: %s", rel, n, truncateLine(line)))
				fileMatches++
				totalMatches++
			}
		}

		if fileSuppressed > 0 {
			results = append(results, fmt.Sprintf("%s: [... %d more matches in this file suppressed ...]", rel, fileSuppressed))
		}

		return nil
	})

	if walkErr != nil {
		return "", walkErr
	}

	if totalSuppressed > 0 {
		results = append(results, fmt.Sprintf("[... %d additional matches suppressed (total limit %d) ...]", totalSuppressed, maxGrepMatchesTotal))
	}

	if len(results) == 0 {
		return "No matches found.", nil
	}

	return strings.Join(results, "\n"), nil
}

func handleDeleteFile(argsJSON string) (string, error) {
	safePath, err := pathArg(argsJSON, "delete_file")
	if err != nil {
		return "", err
	}

	info, err := os.Stat(safePath)
	if err != nil {
		return "", err
	}
	if info.IsDir() {
		return "", fmt.Errorf("cannot delete directory using delete_file; use delete_dir instead")
	}

	if err := os.Remove(safePath); err != nil {
		return "", err
	}
	return "Success", nil
}

func handleCreateDir(argsJSON string) (string, error) {
	safePath, err := pathArg(argsJSON, "create_dir")
	if err != nil {
		return "", err
	}

	if err := os.MkdirAll(safePath, 0755); err != nil {
		return "", err
	}
	return "Success", nil
}

func handleDeleteDir(argsJSON string) (string, error) {
	safePath, err := pathArg(argsJSON, "delete_dir")
	if err != nil {
		return "", err
	}

	info, err := os.Stat(safePath)
	if err != nil {
		return "", err
	}
	if !info.IsDir() {
		return "", fmt.Errorf("cannot delete file using delete_dir; use delete_file instead")
	}

	if err := os.Remove(safePath); err != nil {
		return "", fmt.Errorf("failed to delete directory (it may not be empty): %v", err)
	}
	return "Success", nil
}

// hasGoCommand reports whether the prompt authorizes write operations. The
// token must appear as its own whitespace-delimited word, so "/go" inside a
// path or a sentence does not grant permission. executeTool enforces the
// result, and the system prompt states the rule to the model.
func hasGoCommand(prompt string) bool {
	return slices.Contains(strings.Fields(prompt), "/go")
}

// executeTool dispatches one tool call through the registry, applying the write
// gate: a tool marked IsWrite runs only when this turn's prompt granted
// permission. The error it returns becomes the tool response the model reads,
// so the message is written to be actionable, not just descriptive.
func executeTool(tc ToolCall, writesAllowed bool) (string, error) {
	reg, ok := toolRegistry[tc.Function.Name]
	if !ok {
		return "", fmt.Errorf("Unknown tool: %s", tc.Function.Name)
	}

	if reg.IsWrite && !writesAllowed {
		return "", fmt.Errorf("Permission Denied: The user must explicitly authorize write operations by including '/go' as a separate word in their prompt")
	}

	return reg.Handler(tc.Function.Arguments)
}

// callEndpointStreaming sends one turn's messages to the chat completions
// endpoint and reassembles the streamed reply into a single assistant message.
//
// Text is printed as it arrives rather than buffered, so reasoning and content
// appear live and output can already be on screen by the time an error surfaces
// mid-stream. On error the partially assembled message is discarded by the
// caller; whatever was printed stays printed.
//
// ctx is what bounds the request: cancelling it stops the read loop and ends
// the turn. isFirstTurn only controls whether a leading newline separates this
// turn's output from the banner.
func callEndpointStreaming(ctx context.Context, cfg Config, messages []Message, isFirstTurn bool, log *sessionLog) (Message, error) {
	// Close any reasoning block opened during this call and flush, on every
	// return path (normal end, stream error, or interrupt). Defers run LIFO, so
	// closeThink runs first to write </think>, then flush pushes it to disk.
	if log != nil {
		defer log.flush()
		defer log.closeThink()
	}
	reqBody := ChatRequest{
		Model:           cfg.Model,
		Messages:        messages,
		Tools:           toolSchemas,
		Stream:          true,
		ReasoningEffort: cfg.ReasoningEffort,
	}

	jsonReq, err := json.Marshal(reqBody)
	if err != nil {
		return Message{}, fmt.Errorf("failed to marshal request: %v", err)
	}

	fullUrl := strings.TrimSuffix(cfg.BaseURL, "/") + "/chat/completions"
	req, err := http.NewRequestWithContext(ctx, "POST", fullUrl, bytes.NewBuffer(jsonReq))
	if err != nil {
		return Message{}, fmt.Errorf("failed to create request: %v", err)
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "text/event-stream")
	req.Header.Set("Authorization", "Bearer "+cfg.APIKey)
	req.Header.Set("User-Agent", clientUserAgent)
	if isDomainOrSubdomain(cfg.BaseURL, "opencode.ai") {
		req.Header.Set("X-Opencode-Session", cfg.SessionID)
	}

	fmt.Print("\033[33mWaiting...\033[0m ")
	resp, err := httpClient.Do(req)
	fmt.Print("\r\033[K")
	if err != nil {
		return Message{}, err
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusOK {
		body, _ := io.ReadAll(resp.Body)
		return Message{}, fmt.Errorf("API returned non-OK status %d: %s", resp.StatusCode, string(body))
	}

	var assistantMsg Message
	assistantMsg.Role = "assistant"

	toolCallsMap := make(map[int]*ToolCall)
	maxIdx := -1

	// Track the current output mode to add blank lines on transitions.
	// lastMode == modeNone doubles as "nothing printed yet this turn", so a
	// separate started-printing flag is redundant.
	lastMode := modeNone
	var lastChar rune

	// printDelta renders one streaming delta. modeReasoning prints dimmed,
	// modeContent prints plain. The leading newline (first output of a
	// non-first turn) and the mode-switch separator are mutually exclusive,
	// since both are keyed off lastMode.
	printDelta := func(text string, color string, mode printMode) {
		if text == "" {
			return
		}
		if lastMode == modeNone {
			if !isFirstTurn {
				fmt.Print("\n")
			}
		} else if lastMode != mode {
			if lastChar == '\n' {
				fmt.Print("\n")
			} else {
				fmt.Print("\n\n")
			}
		}
		sanitized := sanitizeForTerminal(text)
		// Log the same sanitized text the terminal shows, minus the ANSI color
		// that is added below. Reasoning is wrapped in <think>/</think> by the
		// logger; the open/close decision rides on the same mode the terminal
		// already tracks, so no extra state is needed here.
		if log != nil {
			if mode == modeReasoning {
				log.writeReasoning(sanitized)
			} else {
				log.writeContent(sanitized)
			}
		}
		if sanitized != "" {
			lastChar = rune(sanitized[len(sanitized)-1])
		}
		if color != "" {
			sanitized = color + sanitized + "\033[0m"
		}
		fmt.Print(sanitized)
		lastMode = mode
	}

	// SSE data lines can far exceed bufio.Scanner's 64KB default token: one
	// chunk carrying a large tool-call arguments delta (a write_file of a big
	// file) would otherwise end the turn with ErrTooLong after output has
	// already been printed.
	scanner := bufio.NewScanner(resp.Body)
	scanner.Buffer(make([]byte, 0, 64*1024), 4<<20)
	for scanner.Scan() {
		line := scanner.Text()
		if line == "" {
			continue
		}
		// SSE allows the space after "data:" to be omitted, and some gateways
		// send CRLF line endings, leaving a trailing '\r' on the payload.
		if strings.HasPrefix(line, "data:") {
			data := strings.TrimSpace(strings.TrimPrefix(line, "data:"))
			if data == "[DONE]" {
				break
			}

			var chunk ChatStreamChunk
			if err := json.Unmarshal([]byte(data), &chunk); err != nil {
				continue
			}

			// An error can arrive as an SSE payload instead of an HTTP status,
			// especially from gateways enforcing auth or usage limits.
			if chunk.Error != nil {
				detail := chunk.Error.Message
				if detail == "" {
					detail = chunk.Error.Type
				}
				if detail == "" && chunk.Error.Code != nil {
					detail = fmt.Sprintf("%v", chunk.Error.Code)
				}
				if detail == "" {
					detail = "unknown error"
				}
				return assistantMsg, fmt.Errorf("API stream error: %s", detail)
			}

			if len(chunk.Choices) == 0 {
				continue
			}

			delta := chunk.Choices[0].Delta

			// Handle Reasoning
			printDelta(delta.Reasoning, "\033[38;5;244m", modeReasoning)
			assistantMsg.Reasoning += delta.Reasoning

			// Handle ReasoningContent
			printDelta(delta.ReasoningContent, "\033[38;5;244m", modeReasoning)
			assistantMsg.ReasoningContent += delta.ReasoningContent

			// Handle Content
			printDelta(delta.Content, "", modeContent)
			assistantMsg.Content += delta.Content

			for _, tc := range delta.ToolCalls {
				// Decide which accumulated call this delta belongs to. Slots are
				// keyed by index, but providers differ in how much help they
				// give, so the default is the next slot past every one seen so
				// far (maxIdx + 1) and each quirk is corrected from there:
				//
				//   - A provider that numbers its calls uses its index as the
				//     slot. If that slot already holds a call with a different
				//     ID, the provider is reusing a single index for sequential
				//     calls, so this delta opens a new call past maxIdx instead.
				//
				//   - A provider that omits index gives no slot to continue into,
				//     so its default slot is empty: fall back to maxIdx, the call
				//     most recently opened, unless the delta and that call both
				//     carry IDs and disagree, which means a new call began.
				//
				// A continuation never re-sends an ID, so a differing ID is the
				// only signal for "this is a new call".
				idx := maxIdx + 1
				if tc.Index != nil {
					idx = *tc.Index
				}
				if prev, taken := toolCallsMap[idx]; taken {
					if tc.ID != "" && prev.ID != "" && prev.ID != tc.ID {
						idx = maxIdx + 1
					}
				} else if tc.Index == nil && maxIdx >= 0 {
					if prev, open := toolCallsMap[maxIdx]; open && (tc.ID == "" || prev.ID == "") {
						idx = maxIdx
					}
				}
				if idx > maxIdx {
					maxIdx = idx
				}

				existing, ok := toolCallsMap[idx]
				if !ok {
					// Copy the delta rather than storing a pointer to the loop
					// variable, which the next iteration overwrites.
					cp := tc
					toolCallsMap[idx] = &cp
					continue
				}

				existing.Function.Name += tc.Function.Name
				existing.Function.Arguments += tc.Function.Arguments
				if tc.ID != "" {
					existing.ID = tc.ID
				}
			}
		}
	}

	if maxIdx != -1 {
		assistantMsg.ToolCalls = make([]ToolCall, 0, maxIdx+1)
		for i := 0; i <= maxIdx; i++ {
			if tc, ok := toolCallsMap[i]; ok {
				// index is a stream-assembly artifact, not part of the shape of
				// an assistant message; leaving it in re-sends it on every later
				// turn, which strict endpoints reject.
				tc.Index = nil
				assistantMsg.ToolCalls = append(assistantMsg.ToolCalls, *tc)
			}
		}
	}

	// A cancelled context (Ctrl-C) or a mid-stream read error surfaces here.
	// Return the partial assistantMsg rather than discarding it: the caller
	// saves the reasoning/output accumulated so far into the context.
	if err := scanner.Err(); err != nil {
		return assistantMsg, fmt.Errorf("error reading stream: %v", err)
	}

	// A stream that produced neither text nor tool calls leaves an empty
	// assistant message that some endpoints reject on the following turn.
	// Surface it as an error instead of silently appending it to the history.
	if _, hasText := trailingText(assistantMsg); !hasText && len(assistantMsg.ToolCalls) == 0 {
		return assistantMsg, fmt.Errorf("API returned an empty response (no content or tool calls)")
	}

	return assistantMsg, nil
}

// trailingText returns the last text an assistant turn produced, preferring
// visible content over either reasoning field, and reports whether the turn
// produced any text at all.
func trailingText(m Message) (string, bool) {
	for _, text := range []string{m.Content, m.ReasoningContent, m.Reasoning} {
		if text != "" {
			return text, true
		}
	}
	return "", false
}

func printUsage() {
	fmt.Println(`Usage: bootstrap [OPTIONS]

Options:
  -u, --url <url>           Endpoint base URL (typically includes '/v1')
  -m, --model <model>       Model to call
  -r, --reasoning <effort>  Reasoning effort (none, low, medium, high)
  -l, --log <dir>           Log the session to <dir>/<start-time>.log
      --help                Show this help message
      --version             Show version and licensing information

Set an API key, if needed, using the OPENAI_API_KEY environment variable.
Unspecified options use OPENAI_BASE_URL, OPENAI_MODEL, OPENAI_REASONING_EFFORT.`)
}

func printVersion() {
	fmt.Println("LLM Terminal Bootstrap")
	fmt.Println(licenseText)
}

// drainInterrupt discards an interrupt that arrived while nothing was
// listening for it, so a leftover signal can neither cancel the next turn nor
// end the session.
func drainInterrupt(ch chan struct{}) {
	select {
	case <-ch:
	default:
	}
}

func main() {
	cfg := Config{
		BaseURL:         os.Getenv("OPENAI_BASE_URL"),
		APIKey:          os.Getenv("OPENAI_API_KEY"),
		Model:           os.Getenv("OPENAI_MODEL"),
		ReasoningEffort: os.Getenv("OPENAI_REASONING_EFFORT"),
		SessionID:       newSessionID(),
	}

	args := os.Args[1:]

	type flagTarget struct {
		dest *string
		name string // canonical long name used in error messages
	}
	valueFlags := map[string]flagTarget{
		"-u":          {&cfg.BaseURL, "--url"},
		"--url":       {&cfg.BaseURL, "--url"},
		"-m":          {&cfg.Model, "--model"},
		"--model":     {&cfg.Model, "--model"},
		"-r":          {&cfg.ReasoningEffort, "--reasoning"},
		"--reasoning": {&cfg.ReasoningEffort, "--reasoning"},
		"-l":          {&cfg.LogDir, "--log"},
		"--log":       {&cfg.LogDir, "--log"},
	}

	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--help":
			printUsage()
			os.Exit(2)
		case "--version":
			printVersion()
			os.Exit(2)
		default:
			if ft, ok := valueFlags[args[i]]; ok {
				if i+1 >= len(args) {
					fmt.Printf("Error: %s requires a value\n", ft.name)
					os.Exit(1)
				}
				*ft.dest = args[i+1]
				i++
				continue
			}
			fmt.Printf("Unknown option: %s\n", args[i])
			printUsage()
			os.Exit(1)
		}
	}

	if cfg.BaseURL == "" {
		fmt.Println("Must set an endpoint base URL via OPENAI_BASE_URL or --url.")
		os.Exit(1)
	}

	cfg.BaseURL = strings.TrimSuffix(cfg.BaseURL, "/")

	sigChan := make(chan os.Signal, 1)
	signal.Notify(sigChan, os.Interrupt, syscall.SIGTERM)

	// One goroutine owns sigChan, so no two selects can race for the same
	// signal. It republishes each interrupt to interruptChan, which readLine and
	// the current turn both listen to; drainInterrupt handles signals that
	// arrive while nothing is listening.
	interruptChan := make(chan struct{}, 1)
	go func() {
		for range sigChan {
			select {
			case interruptChan <- struct{}{}:
			default:
			}
		}
	}()

	// With -l/--log, open <dir>/<start-time>.log using the starting time and
	// mirror everything the terminal prints into it. A failure to open the log
	// is fatal, consistent with the other option errors.
	var log *sessionLog
	if cfg.LogDir != "" {
		var err error
		log, err = newSessionLog(cfg.LogDir, time.Now())
		if err != nil {
			fmt.Printf("Error: cannot open log in %q: %v\n", cfg.LogDir, err)
			os.Exit(1)
		}
		defer log.Close()
		activeLog = log
	}

	fmt.Println("\033[1mLLM Terminal Bootstrap (Ctrl-C to interrupt or exit)\033[0m")
	fmt.Printf("\033[1mURL:\033[0m %s/chat/completions\n", cfg.BaseURL)
	if cfg.Model != "" {
		fmt.Printf("\033[1mModel:\033[0m %s\n", cfg.Model)
	}
	if cfg.ReasoningEffort != "" {
		fmt.Printf("\033[1mEffort:\033[0m %s\n", cfg.ReasoningEffort)
	}
	if log != nil {
		log.logPlain("LLM Terminal Bootstrap (Ctrl-C to interrupt or exit)")
		log.logPlain("URL: " + cfg.BaseURL + "/chat/completions")
		if cfg.Model != "" {
			log.logPlain("Model: " + cfg.Model)
		}
		if cfg.ReasoningEffort != "" {
			log.logPlain("Effort: " + cfg.ReasoningEffort)
		}
		log.flush()
	}

	var messages []Message
	messages = append(messages, Message{
		Role: "system",
		Content: "You are a coding assistant that reads and edits files in the current working directory. " +
			"Paths are relative to it; you cannot access files outside it or hidden files (names starting with a dot)." +
			"\n\n" +
			"Prefer surgical updates to files over full rewrites: " +
			"Use read_block to locate the specific section you want to change, " +
			"then use write_block to replace only that specific block." +
			"\n\n" +
			"You can not write to the filesystem without permission from the user. " +
			"They grant this permission by putting '/go' as a separate word in their prompt. " +
			"Do not make changes beyond those authorized by the '/go' prompt.",
	})

	reader := bufio.NewReader(os.Stdin)
	inputChan := make(chan string)
	errChan := make(chan error)

	go func() {
		for {
			line, err := reader.ReadString('\n')
			if err != nil {
				errChan <- err
				return
			}
			inputChan <- line
		}
	}()

	// readLine prints prompt and waits for one line, returning ok=false when the
	// session should end: Ctrl-C, or stdin closed. The background goroutine is
	// the sole reader of `reader`, so every read — including the continuation
	// lines of a multiline block — goes through inputChan; calling reader from
	// here too would use the same bufio.Reader from two goroutines and
	// interleave/lose lines.
	readLine := func(prompt string) (string, bool) {
		drainInterrupt(interruptChan)
		fmt.Print(prompt)
		select {
		case <-interruptChan:
			return "", false
		case err := <-errChan:
			if err != io.EOF {
				fmt.Printf("\033[31m[Error]\033[0m reading input: %v\n", err)
			}
			return "", false
		case line := <-inputChan:
			return line, true
		}
	}

	for {
		line, ok := readLine("\n$ ")
		if !ok {
			return
		}
		userPrompt := strings.TrimSpace(line)

		if userPrompt == `"""` {
			var buffer bytes.Buffer
			for {
				l, ok := readLine("> ")
				if !ok {
					return
				}
				if strings.TrimSpace(l) == `"""` {
					break
				}
				buffer.WriteString(l)
			}
			userPrompt = strings.TrimSpace(buffer.String())
		}

		if userPrompt == "" {
			continue
		}

		messages = append(messages, Message{Role: "user", Content: userPrompt})
		writesAllowed := hasGoCommand(userPrompt)
		if log != nil {
			log.logPlain("$ " + userPrompt)
			log.flush()
		}
		fmt.Println()

		// Each turn gets its own context so one Ctrl-C ends exactly one turn.
		// This goroutine turns the single published interrupt into cancel(); a
		// turn that finishes on its own closes turnCtx and lets the goroutine
		// exit instead, so it never outlives the turn it belongs to.
		turnCtx, cancel := context.WithCancel(context.Background())

		go func() {
			select {
			case <-interruptChan:
				cancel()
			case <-turnCtx.Done():
			}
		}()

		for i := 0; ; i++ {
			assistantMsg, err := callEndpointStreaming(turnCtx, cfg, messages, i == 0, log)

			if err != nil {
				if turnCtx.Err() != nil {
					// Ctrl-C cut the stream short. Keep whatever reasoning or
					// output was already streamed, and mark it as interrupted so
					// the model can see the turn was cut off rather than finished.
					if assistantMsg.Reasoning != "" || assistantMsg.ReasoningContent != "" ||
						assistantMsg.Content != "" || len(assistantMsg.ToolCalls) > 0 {
						if assistantMsg.Content == "" {
							assistantMsg.Content = "[Request interrupted by user]"
						} else {
							assistantMsg.Content += "\n\n[Request interrupted by user]"
						}
						messages = append(messages, assistantMsg)
						// Answer any tool_calls the partial turn emitted, so the
						// next request is not poisoned by unanswered calls.
						for _, tc := range assistantMsg.ToolCalls {
							messages = append(messages, Message{
								Role:       "tool",
								Content:    "Error: interrupted by the user before this tool ran",
								ToolCallID: tc.ID,
							})
						}
					}
					fmt.Println("\nInterrupted! Returning to prompt...")
					if log != nil {
						log.logPlain("Interrupted! Returning to prompt...")
					}
				} else {
					fmt.Printf("\033[31m[Error]\033[0m Request failed: %v\n", err)
					if log != nil {
						log.logPlain("[Error] Request failed: " + err.Error())
					}
				}
				break
			}

			// The assistant message is appended verbatim: its Reasoning and
			// ReasoningContent travel with this turn's tool calls and are sent
			// back to the server exactly as the stream provided them.
			messages = append(messages, assistantMsg)

			// Close the printed turn on a newline, whichever stream produced
			// the text that ended up on screen.
			if text, ok := trailingText(assistantMsg); ok && !strings.HasSuffix(text, "\n") {
				fmt.Print("\n")
			}

			if len(assistantMsg.ToolCalls) == 0 {
				break
			}

			for _, tc := range assistantMsg.ToolCalls {
				// Every tool_call in the assistant message needs a matching
				// tool response, including calls an interrupt skipped: an
				// assistant message with unanswered tool_calls makes the next
				// request fail, so one Ctrl-C would poison the whole session.
				result := "Error: interrupted by the user before this tool ran"
				if turnCtx.Err() == nil {
					var err error
					result, err = executeTool(tc, writesAllowed)
					if err != nil {
						fmt.Printf("\033[31m[Error]\033[0m %s: %v\n", tc.Function.Name, err)
						if log != nil {
							log.logPlain(fmt.Sprintf("[Error] %s: %v", tc.Function.Name, err))
						}
						result = fmt.Sprintf("Error: %v", err)
					}
				}
				messages = append(messages, Message{
					Role:       "tool",
					Content:    result,
					ToolCallID: tc.ID,
				})
			}
			if turnCtx.Err() != nil {
				break
			}
		}
		cancel()
	}
}
