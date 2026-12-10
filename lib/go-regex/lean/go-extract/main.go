// Command go-regex-extract lowers selected Go regexp kernels to Lean.
package main

import (
	"bytes"
	"crypto/sha256"
	"fmt"
	"go/ast"
	"go/constant"
	"go/importer"
	"go/parser"
	"go/token"
	"go/types"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"unicode"
)

// The allowlist selects declarations, not translations of their bodies.
var kernels = []string{
	"Syntax.IsWordChar", "Syntax.EmptyOpContext", "Syntax.Inst.MatchEmptyWidth",
	"Syntax.Inst.MatchRunePos", "Syntax.Inst.MatchRune",
	"Syntax.isalnum", "Syntax.isValidCaptureName", "Syntax.matchRune", "Syntax.unhex",
	"Syntax.makePatchList", "Syntax.patchList.patch", "Syntax.patchList.append",
	"Regexp.newLazyFlag", "Regexp.lazyFlag.matchFlag", "Regexp.extract",
}

type imports struct {
	types.Importer
	syntax *types.Package
}

func (i imports) Import(path string) (*types.Package, error) {
	if path == "regexp/syntax" {
		return i.syntax, nil
	}
	return i.Importer.Import(path)
}

type source struct {
	name string
	sum  [32]byte
}

type packageAST struct {
	pkg   *types.Package
	files []*ast.File
	info  *types.Info
}

type extractor struct {
	root    string
	fset    *token.FileSet
	sources []source
	out     bytes.Buffer
}

func (e *extractor) check(path, dir string, imp types.Importer) packageAST {
	entries, err := os.ReadDir(dir)
	must(err)
	var files []*ast.File
	for _, ent := range entries {
		name := ent.Name()
		if ent.IsDir() || !strings.HasSuffix(name, ".go") || strings.HasSuffix(name, "_test.go") {
			continue
		}
		full := filepath.Join(dir, name)
		data, err := os.ReadFile(full)
		must(err)
		rel, err := filepath.Rel(e.root, full)
		must(err)
		e.sources = append(e.sources, source{filepath.ToSlash(rel), sha256.Sum256(data)})
		file, err := parser.ParseFile(e.fset, full, data, parser.SkipObjectResolution)
		must(err)
		files = append(files, file)
	}
	info := &types.Info{
		Types: make(map[ast.Expr]types.TypeAndValue), Defs: make(map[*ast.Ident]types.Object),
		Uses: make(map[*ast.Ident]types.Object), Selections: make(map[*ast.SelectorExpr]*types.Selection),
	}
	cfg := types.Config{Importer: imp, GoVersion: typesVersion(), Sizes: types.SizesFor("gc", "amd64")}
	pkg, err := cfg.Check(path, e.fset, files, info)
	must(err)
	return packageAST{pkg, files, info}
}

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func (e *extractor) fail(n ast.Node, why string) {
	panic(fmt.Errorf("%s: %s (%T)", e.fset.PositionFor(n.Pos(), false), why, n))
}

func (e *extractor) line(depth int, format string, args ...any) {
	fmt.Fprintf(&e.out, "%s", strings.Repeat("  ", depth))
	fmt.Fprintf(&e.out, format, args...)
	e.out.WriteByte('\n')
}

func (e *extractor) origin(pos, end token.Pos) {
	p := e.fset.PositionFor(pos, false)
	rel, err := filepath.Rel(e.root, p.Filename)
	must(err)
	e.line(0, "-- GOROOT/src/regexp/%s:%d-%d", filepath.ToSlash(rel), p.Line, e.fset.PositionFor(end, false).Line)
}

func (e *extractor) structure(pkg packageAST, name string, fields ...string) {
	obj := pkg.pkg.Scope().Lookup(name)
	s := obj.Type().Underlying().(*types.Struct)
	e.origin(obj.Pos(), s.Field(s.NumFields()-1).Pos())
	e.line(0, "structure Syntax.%s where", name)
	for i := 0; i < s.NumFields(); i++ {
		f := s.Field(i)
		if len(fields) != 0 && f.Name() != fields[0] {
			continue
		}
		e.line(1, "%s : %s", f.Name(), leanType(f.Type()))
		if len(fields) != 0 {
			fields = fields[1:]
			if len(fields) == 0 {
				break
			}
		}
	}
	e.line(1, "deriving Inhabited")
	e.line(0, "")
}

func ident(name string) string { return "go_" + name }

func deref(t types.Type) types.Type {
	if p, ok := types.Unalias(t).(*types.Pointer); ok {
		return types.Unalias(p.Elem())
	}
	return types.Unalias(t)
}

func leanType(t types.Type) string {
	t = deref(t)
	switch v := t.Underlying().(type) {
	case *types.Basic:
		switch v.Kind() {
		case types.Bool, types.UntypedBool:
			return "Bool"
		case types.Int, types.Int32, types.UntypedInt, types.UntypedRune:
			return "Int"
		case types.Uint, types.Uint64:
			return "UInt64"
		case types.Uint8:
			return "UInt8"
		case types.Uint16:
			return "UInt16"
		case types.Uint32:
			return "UInt32"
		case types.String:
			return "List Char"
		}
	case *types.Slice:
		return "List " + leanType(v.Elem())
	case *types.Struct:
		return "Syntax." + t.(*types.Named).Obj().Name()
	}
	panic(fmt.Errorf("unsupported Go type %s", t))
}

func functionName(f *types.Func) string {
	if f.Pkg() == nil {
		return f.Name()
	}
	var prefix string
	switch f.Pkg().Path() {
	case "regexp/syntax":
		prefix = "Syntax."
	case "regexp":
		prefix = "Regexp."
	default:
		return f.Pkg().Path() + "." + f.Name()
	}
	if recv := f.Signature().Recv(); recv != nil {
		prefix += deref(recv.Type()).(*types.Named).Obj().Name() + "."
	}
	if f.Name() == "match" {
		return prefix + "matchFlag"
	}
	return prefix + f.Name()
}

type loop struct {
	state []types.Object
}

type borrow struct{ owner, field, index string }

type lower struct {
	*extractor
	info        *types.Info
	name        string
	decl        *ast.FuncDecl
	sig         *types.Signature
	mutable     map[types.Object]bool
	types       map[types.Object]string
	borrowed    map[types.Object]borrow
	digitIndex  types.Object // Holds the scanner's shadowing loop index.
	loops       int
	inLoop      *loop
	option      bool
	state       *types.Var // The mutable Prog argument, returned explicitly.
	extra       string     // External library calls of the selected kernel.
	plainReturn string
}

func (l *lower) object(id *ast.Ident) types.Object {
	if obj := l.info.Defs[id]; obj != nil {
		return obj
	}
	return l.info.Uses[id]
}

func (l *lower) local(obj types.Object) string {
	if obj == l.digitIndex {
		return "go_digitIndex"
	}
	return ident(obj.Name())
}

func (l *lower) objType(obj types.Object) string {
	if t := l.types[obj]; t != "" {
		return t
	}
	return leanType(obj.Type())
}

func (l *lower) recordLocals() {
	ast.Inspect(l.decl.Body, func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.ForStmt:
			if l.name == "Syntax.Inst.MatchRunePos" || l.name == "Syntax.matchRune" || l.name == "Regexp.extract" {
				// Counting and search indexes are nonnegative on Go's no-panic domain.
				// Go's midpoint lo+hi is at most the slice length on that domain.
				if init, ok := n.Init.(*ast.AssignStmt); ok {
					if id, ok := init.Lhs[0].(*ast.Ident); ok && l.objType(l.object(id)) == "Int" {
						if basic, ok := l.object(id).Type().Underlying().(*types.Basic); ok && basic.Kind() == types.Int {
							l.types[l.object(id)] = "Nat"
							if l.name == "Regexp.extract" {
								l.digitIndex = l.object(id)
							}
						}
					}
				}
			}
		case *ast.AssignStmt:
			for _, lhs := range n.Lhs {
				if id, ok := lhs.(*ast.Ident); ok && l.info.Defs[id] == nil {
					l.mutable[l.object(id)] = true
				}
			}
			if n.Tok == token.DEFINE && len(n.Lhs) == 1 {
				id := n.Lhs[0].(*ast.Ident)
				switch l.name + "." + id.Name {
				case "Syntax.Inst.MatchRunePos.lo", "Syntax.Inst.MatchRunePos.hi", "Syntax.Inst.MatchRunePos.m", "Regexp.extract.i":
					l.types[l.object(id)] = "Nat"
				}
			}
		case *ast.IncDecStmt:
			if id, ok := n.X.(*ast.Ident); ok {
				l.mutable[l.object(id)] = true
			}
		}
		return true
	})
}

func tuple(xs []string, sep, empty string) string {
	switch len(xs) {
	case 0:
		return empty
	case 1:
		return xs[0]
	default:
		return "(" + strings.Join(xs, sep) + ")"
	}
}

func zero(t string) string {
	if strings.HasPrefix(t, "List ") {
		return "[]"
	}
	if t == "Bool" {
		return "false"
	}
	return "0"
}

func (l *lower) function() {
	l.recordLocals()
	var params []*types.Var
	if recv := l.sig.Recv(); recv != nil {
		params = append(params, recv)
	}
	for p := range l.sig.Params().Variables() {
		params = append(params, p)
	}
	if l.name == "Syntax.patchList.patch" || l.name == "Syntax.patchList.append" {
		l.state = params[1]
		l.mutable[l.state] = true
	}
	l.option = l.state != nil || l.name == "Syntax.Inst.MatchEmptyWidth"
	var returns []string
	for r := range l.sig.Results().Variables() {
		returns = append(returns, leanType(r.Type()))
	}
	if l.state != nil {
		returns = append(returns, leanType(l.state.Type()))
	}
	l.plainReturn = tuple(returns, " × ", "Unit")
	result := l.plainReturn
	if l.option {
		result = "Option " + result
	}
	l.origin(l.decl.Pos(), l.decl.End())
	fmt.Fprintf(&l.out, "def %s%s", l.name, l.extra)
	for _, p := range params {
		name := ident(p.Name())
		if l.mutable[p] {
			name += "_in"
		}
		fmt.Fprintf(&l.out, " (%s : %s)", name, l.objType(p))
	}
	fmt.Fprintf(&l.out, " : %s := Id.run do\n", result)
	for _, p := range params {
		if l.mutable[p] {
			l.bind(1, p, ident(p.Name())+"_in")
		}
	}
	for r := range l.sig.Results().Variables() {
		if r.Name() != "" {
			l.bind(1, r, zero(l.objType(r)))
		}
	}
	l.block(1, l.decl.Body.List)
	if l.sig.Results().Len() == 0 {
		l.ret(1, nil)
	}
	l.line(0, "")
}

func (l *lower) bind(d int, obj types.Object, val string) {
	mut := ""
	if l.mutable[obj] {
		mut = "mut "
	}
	l.line(d, "let %s%s : %s := %s", mut, l.local(obj), l.objType(obj), val)
}

func (l *lower) exprType(e ast.Expr) string {
	switch e := ast.Unparen(e).(type) {
	case *ast.Ident:
		if override := l.types[l.object(e)]; override != "" {
			return override
		}
	case *ast.CallExpr:
		if id, ok := e.Fun.(*ast.Ident); ok && id.Name == "len" {
			return "Nat"
		}
	case *ast.IndexExpr:
		if l.exprType(e.X) == "List Char" {
			return "Char"
		}
	case *ast.BinaryExpr:
		if l.info.TypeOf(e) != types.Typ[types.Bool] && l.info.TypeOf(e) != types.Typ[types.UntypedBool] {
			if l.exprType(e.X) == "Nat" && (l.info.Types[e.Y].Value != nil || l.exprType(e.Y) == "Nat") {
				return "Nat"
			}
		}
	}
	return leanType(l.info.TypeOf(e))
}

func convert(val, from, to string) string {
	if from == to || to == "" {
		return val
	}
	if from == "Char" {
		from, val = "Nat", "("+val+").toNat"
	}
	if to == "Nat" && (from == "Int" || strings.HasPrefix(from, "UInt")) {
		return "(" + val + ").toNat"
	}
	if to == "Int" {
		switch from {
		case "Nat":
			return "(Int.ofNat " + val + ")"
		case "UInt32", "UInt64":
			return "((" + val + ").toBitVec.truncate 32).toInt"
		}
	}
	if strings.HasPrefix(to, "UInt") {
		if from == "Int" {
			return "(" + to + ".ofInt " + val + ")"
		}
		if from == "Nat" {
			return "(" + to + ".ofNat " + val + ")"
		}
		if strings.HasPrefix(from, "UInt") {
			return "(" + to + ".ofNat (" + val + ").toNat)"
		}
	}
	panic(fmt.Errorf("unsupported cast from %s to %s of %s", from, to, val))
}

var binary = map[token.Token]string{
	token.ADD: "+", token.SUB: "-", token.MUL: "*", token.QUO: "/", token.REM: "%",
	token.EQL: "==", token.NEQ: "!=", token.LSS: "<", token.LEQ: "≤", token.GTR: ">", token.GEQ: "≥",
	token.LAND: "&&", token.LOR: "||", token.AND: "&&&", token.OR: "|||", token.XOR: "^^^",
	token.SHL: "<<<", token.SHR: ">>>",
}

func (l *lower) expression(e ast.Expr, want string) string {
	e = ast.Unparen(e)
	if val := l.info.Types[e].Value; val != nil {
		switch val.Kind() {
		case constant.Bool:
			return val.String()
		case constant.Int:
			if want == "" {
				want = l.exprType(e)
			}
			if want == "Char" {
				return "(Char.ofNat " + val.ExactString() + ")"
			}
			return fmt.Sprintf("(%s : %s)", val.ExactString(), want)
		case constant.String:
			if constant.StringVal(val) == "" {
				return "([] : List Char)"
			}
		}
		l.fail(e, "unsupported literal")
	}
	t := l.exprType(e)
	var value string
	switch e := e.(type) {
	case *ast.Ident:
		if b, ok := l.borrowed[l.object(e)]; ok {
			value = fmt.Sprintf("%s.%s[%s]!", b.owner, b.field, b.index)
		} else {
			value = l.local(l.object(e))
		}
	case *ast.SelectorExpr:
		if l.info.Selections[e] == nil || l.info.Selections[e].Kind() != types.FieldVal {
			l.fail(e, "unsupported selector")
		}
		value = fmt.Sprintf("(%s).%s", l.expression(e.X, ""), e.Sel.Name)
	case *ast.IndexExpr:
		value = fmt.Sprintf("(%s)[%s]!", l.expression(e.X, ""), l.expression(e.Index, "Nat"))
	case *ast.SliceExpr:
		if t != "List Char" || e.Slice3 || (e.Low != nil && e.High != nil) {
			l.fail(e, "only string prefix/suffix slicing is supported")
		}
		if e.High == nil {
			value = fmt.Sprintf("(%s).drop %s", l.expression(e.X, ""), l.expression(e.Low, "Nat"))
		} else {
			value = fmt.Sprintf("(%s).take %s", l.expression(e.X, ""), l.expression(e.High, "Nat"))
		}
	case *ast.UnaryExpr:
		if e.Op != token.NOT {
			l.fail(e, "unsupported unary operator")
		}
		value = "!" + l.expression(e.X, "Bool")
	case *ast.BinaryExpr:
		op, ok := binary[e.Op]
		if !ok {
			l.fail(e, "unsupported binary operator")
		}
		operand := t
		if t == "Bool" && e.Op != token.LAND && e.Op != token.LOR {
			operand = l.exprType(e.X)
			if l.info.Types[e.X].Value != nil && l.info.Types[e.Y].Value == nil {
				operand = l.exprType(e.Y)
			}
		}
		value = fmt.Sprintf("(%s %s %s)", l.expression(e.X, operand), op, l.expression(e.Y, operand))
		switch e.Op {
		case token.LSS, token.LEQ, token.GTR, token.GEQ:
			value = "decide " + value
		}
	case *ast.CallExpr:
		value, t = l.call(e, want)
	case *ast.CompositeLit:
		st := deref(l.info.TypeOf(e)).Underlying().(*types.Struct)
		if len(e.Elts) != st.NumFields() {
			l.fail(e, "only complete positional struct literals are supported")
		}
		var fields []string
		for i, elt := range e.Elts {
			fields = append(fields, l.expression(elt, leanType(st.Field(i).Type())))
		}
		value = "(⟨" + strings.Join(fields, ", ") + "⟩ : " + t + ")"
	default:
		l.fail(e, "unsupported expression")
	}
	return "(" + convert(value, t, want) + ")"
}

func (l *lower) callObject(e ast.Expr) types.Object {
	switch e := e.(type) {
	case *ast.Ident:
		return l.object(e)
	case *ast.SelectorExpr:
		return l.object(e.Sel)
	default:
		l.fail(e, "unsupported call target")
		return nil
	}
}

func (l *lower) call(e *ast.CallExpr, want string) (string, string) {
	if l.info.Types[e.Fun].IsType() {
		// On the slice-index domain, the Go uint cast in the midpoint preserves lo+hi.
		if want == "Nat" {
			if b, ok := e.Args[0].(*ast.BinaryExpr); ok && b.Op == token.SHR {
				if u, ok := b.X.(*ast.CallExpr); ok && l.info.TypeOf(u) == types.Typ[types.Uint] {
					return fmt.Sprintf("(%s >>> %s)", l.expression(u.Args[0], "Nat"), l.expression(b.Y, "Nat")), "Nat"
				}
			}
		}
		t := l.exprType(e)
		return l.expression(e.Args[0], t), t
	}
	obj := l.callObject(e.Fun)
	if obj == types.Universe.Lookup("len") {
		return "(" + l.expression(e.Args[0], "") + ").length", "Nat"
	}
	f, ok := obj.(*types.Func)
	if !ok || e.Ellipsis.IsValid() {
		l.fail(e, "unsupported call")
	}
	name := functionName(f)
	var args []string
	switch name {
	case "unicode.SimpleFold":
		name = "go_simpleFold"
	case "unicode.IsLetter":
		return "go_isLetter " + l.expression(e.Args[0], "Char"), "Bool"
	case "unicode.IsDigit":
		return "go_isDigit " + l.expression(e.Args[0], "Char"), "Bool"
	case "Syntax.Inst.MatchRunePos":
		args = append(args, "go_simpleFold")
	default:
		allowed := false
		for _, k := range kernels {
			allowed = allowed || name == k
		}
		if !allowed {
			l.fail(e, "unsupported call to "+name)
		}
	}
	if sel, ok := e.Fun.(*ast.SelectorExpr); ok && l.info.Selections[sel] != nil {
		args = append(args, l.expression(sel.X, ""))
	}
	for i, a := range e.Args {
		args = append(args, l.expression(a, leanType(f.Signature().Params().At(i).Type())))
	}
	return name + " " + strings.Join(args, " "), l.exprType(e)
}

func (l *lower) block(d int, stmts []ast.Stmt) {
	for _, s := range stmts {
		l.stmt(d, s)
	}
}

func (l *lower) returned(exprs []ast.Expr) string {
	var out []string
	for i := range l.sig.Results().Len() {
		r := l.sig.Results().At(i)
		if len(exprs) == 0 {
			out = append(out, ident(r.Name()))
		} else {
			out = append(out, l.expression(exprs[i], leanType(r.Type())))
		}
	}
	if l.state != nil {
		out = append(out, ident(l.state.Name()))
	}
	return tuple(out, ", ", "()")
}

func (l *lower) ret(d int, exprs []ast.Expr) {
	val := l.returned(exprs)
	if l.option {
		val = "(some " + val + ")"
	}
	if l.inLoop != nil {
		val = ".ret " + val
	}
	l.line(d, "return %s", val)
}

func (l *lower) failReturn(d int) {
	if !l.option {
		panic("this kernel does not model panic")
	}
	if l.inLoop == nil {
		l.line(d, "return none")
	} else {
		l.line(d, "return .ret none")
	}
}

func (l *lower) stmt(d int, stmt ast.Stmt) {
	switch s := stmt.(type) {
	case *ast.ReturnStmt:
		l.ret(d, s.Results)
	case *ast.DeclStmt:
		decl := s.Decl.(*ast.GenDecl)
		if decl.Tok != token.VAR {
			l.fail(s, "expected variable declaration")
		}
		for _, spec := range decl.Specs {
			v := spec.(*ast.ValueSpec)
			for i, id := range v.Names {
				obj := l.object(id)
				val := zero(l.objType(obj))
				if len(v.Values) != 0 {
					val = l.expression(v.Values[i], l.objType(obj))
				}
				l.bind(d, obj, val)
			}
		}
	case *ast.AssignStmt:
		l.assign(d, s)
	case *ast.IncDecStmt:
		id := s.X.(*ast.Ident)
		op := "+"
		if s.Tok == token.DEC {
			op = "-"
		}
		name := l.local(l.object(id))
		l.line(d, "%s := %s %s 1", name, name, op)
	case *ast.IfStmt:
		if s.Init != nil {
			l.stmt(d, s.Init)
		}
		l.line(d, "if %s then", l.expression(s.Cond, "Bool"))
		l.block(d+1, s.Body.List)
		if s.Else != nil {
			l.line(d, "else")
			if block, ok := s.Else.(*ast.BlockStmt); ok {
				l.block(d+1, block.List)
			} else {
				l.stmt(d+1, s.Else)
			}
		}
	case *ast.SwitchStmt:
		l.switchStmt(d, s)
	case *ast.ForStmt:
		if l.name == "Regexp.extract" && s.Init == nil {
			l.scan(d, s)
		} else {
			l.forStmt(d, s)
		}
	case *ast.RangeStmt:
		l.rangeStmt(d, s)
	case *ast.BranchStmt:
		if l.inLoop == nil || s.Tok != token.BREAK || s.Label != nil {
			l.fail(s, "unsupported branch")
		}
		l.line(d, "return .stop %s", l.loopTuple(l.inLoop, false, ""))
	case *ast.ExprStmt:
		if e, ok := s.X.(*ast.CallExpr); ok && l.callObject(e.Fun) == types.Universe.Lookup("panic") {
			l.failReturn(d)
		} else {
			l.fail(s, "unsupported call statement")
		}
	default:
		l.fail(s, "unsupported statement")
	}
}

func (l *lower) assign(d int, s *ast.AssignStmt) {
	if len(s.Lhs) != 1 || len(s.Rhs) != 1 {
		l.fail(s, "unsupported parallel assignment")
	}
	switch dst := s.Lhs[0].(type) {
	case *ast.Ident:
		obj := l.object(dst)
		if s.Tok == token.DEFINE {
			if u, ok := s.Rhs[0].(*ast.UnaryExpr); ok && u.Op == token.AND {
				idx, ok := u.X.(*ast.IndexExpr)
				if !ok {
					l.fail(u, "only borrows of Prog slice elements are supported")
				}
				sel := idx.X.(*ast.SelectorExpr)
				owner := sel.X.(*ast.Ident)
				if l.object(owner) != l.state {
					l.fail(u, "borrow does not reference the mutable Prog")
				}
				key := ident(dst.Name) + "_index"
				l.line(d, "let %s : Nat := %s", key, l.expression(idx.Index, "Nat"))
				l.line(d, "if %s ≥ %s.%s.length then", key, ident(owner.Name), sel.Sel.Name)
				l.failReturn(d + 1)
				l.borrowed[obj] = borrow{ident(owner.Name), sel.Sel.Name, key}
				return
			}
			l.bind(d, obj, l.expression(s.Rhs[0], l.objType(obj)))
			return
		}
		t := l.objType(obj)
		val := l.expression(s.Rhs[0], t)
		if s.Tok != token.ASSIGN {
			op, ok := binary[s.Tok-token.ADD_ASSIGN+token.ADD]
			if s.Tok == token.AND_NOT_ASSIGN {
				val = fmt.Sprintf("(%s &&& ~~~%s)", l.local(obj), val)
			} else if ok {
				val = fmt.Sprintf("(%s %s %s)", l.local(obj), op, val)
			} else {
				l.fail(s, "unsupported compound assignment")
			}
		}
		l.line(d, "%s := %s", l.local(obj), val)
	case *ast.SelectorExpr:
		id := dst.X.(*ast.Ident)
		b, ok := l.borrowed[l.object(id)]
		if !ok || s.Tok != token.ASSIGN {
			l.fail(s, "unsupported field assignment")
		}
		l.line(d, "%s := { %s with %s := %s.%s.set %s { %s.%s[%s]! with %s := %s } }",
			b.owner, b.owner, b.field, b.owner, b.field, b.index, b.owner, b.field, b.index,
			dst.Sel.Name, l.expression(s.Rhs[0], l.exprType(dst)))
	default:
		l.fail(s, "unsupported assignment destination")
	}
}

func (l *lower) switchStmt(d int, s *ast.SwitchStmt) {
	if s.Init != nil {
		l.stmt(d, s.Init)
	}
	var t string
	if s.Tag != nil {
		t = l.exprType(s.Tag)
		l.line(d, "let go_tag := %s", l.expression(s.Tag, t))
	}
	var fallback []ast.Stmt
	for i, raw := range s.Body.List {
		c := raw.(*ast.CaseClause)
		if len(c.List) == 0 {
			fallback = c.Body
			continue
		}
		var conds []string
		for _, cond := range c.List {
			if s.Tag == nil {
				conds = append(conds, l.expression(cond, "Bool"))
			} else {
				conds = append(conds, "go_tag == "+l.expression(cond, t))
			}
		}
		keyword := "else if"
		if i == 0 || (i == 1 && fallback != nil) {
			keyword = "if"
		}
		l.line(d, "%s %s then", keyword, strings.Join(conds, " || "))
		l.block(d+1, c.Body)
	}
	if fallback != nil {
		l.line(d, "else")
		l.block(d+1, fallback)
	}
}

func (l *lower) rangeStmt(d int, r *ast.RangeStmt) {
	// Lower a range loop with a single early-return guard to List.all.
	if r.Tok != token.DEFINE || r.Key.(*ast.Ident).Name != "_" || l.exprType(r.X) != "List Char" || len(r.Body.List) != 1 {
		l.fail(r, "unsupported string range loop")
	}
	guard, ok := r.Body.List[0].(*ast.IfStmt)
	if !ok || guard.Init != nil || guard.Else != nil || len(guard.Body.List) != 1 {
		l.fail(r, "expected an early return from the string range loop")
	}
	ret, ok := guard.Body.List[0].(*ast.ReturnStmt)
	if !ok {
		l.fail(guard, "expected return from the string range loop")
	}
	c := r.Value.(*ast.Ident)
	// range binds a decoded Char, which is converted to the Go rune when used.
	l.types[l.object(c)] = "Char"
	l.line(d, "if !((%s).all (fun %s => !%s)) then", l.expression(r.X, ""), ident(c.Name), l.expression(guard.Cond, "Bool"))
	l.ret(d+1, ret.Results)
}

func (l *lower) scan(d int, s *ast.ForStmt) {
	// Re-index the UTF-8 byte cursor by decoded character. A successful decode
	// advances by exactly one character; ASCII delimiters remain single-byte.
	// Verify every part of this loop idiom before erasing the byte width.
	cond, ok := s.Cond.(*ast.BinaryExpr)
	if !ok || cond.Op != token.LSS || s.Post != nil || len(s.Body.List) != 3 {
		l.fail(s, "unsupported UTF-8 scanning loop")
	}
	index := cond.X.(*ast.Ident)
	length := cond.Y.(*ast.CallExpr)
	text := length.Args[0].(*ast.Ident)
	dec := s.Body.List[0].(*ast.AssignStmt)
	if dec.Tok != token.DEFINE || len(dec.Lhs) != 2 || len(dec.Rhs) != 1 {
		l.fail(dec, "expected rune and width from decoder")
	}
	call := dec.Rhs[0].(*ast.CallExpr)
	part := call.Args[0].(*ast.SliceExpr)
	guard := s.Body.List[1].(*ast.IfStmt)
	step := s.Body.List[2].(*ast.AssignStmt)
	if l.callObject(length.Fun) != types.Universe.Lookup("len") || len(length.Args) != 1 ||
		functionName(l.callObject(call.Fun).(*types.Func)) != "unicode/utf8.DecodeRuneInString" || len(call.Args) != 1 ||
		part.Slice3 || part.High != nil || l.object(part.X.(*ast.Ident)) != l.object(text) ||
		l.object(part.Low.(*ast.Ident)) != l.object(index) || guard.Init != nil || guard.Else != nil ||
		len(guard.Body.List) != 1 || step.Tok != token.ADD_ASSIGN || len(step.Lhs) != 1 || len(step.Rhs) != 1 ||
		l.object(step.Lhs[0].(*ast.Ident)) != l.object(index) || l.object(step.Rhs[0].(*ast.Ident)) != l.object(dec.Lhs[1].(*ast.Ident)) {
		l.fail(s, "expected a decode, a break guard, and an advance by the decoded width")
	}
	br := guard.Body.List[0].(*ast.BranchStmt)
	if br.Tok != token.BREAK || br.Label != nil {
		l.fail(br, "expected a local break")
	}
	r := dec.Lhs[0].(*ast.Ident)
	l.types[l.object(r)] = "Char"
	l.line(d, "%s := %s + (((%s).drop %s).takeWhile (fun %s => !%s)).length",
		ident(index.Name), ident(index.Name), ident(text.Name), ident(index.Name), ident(r.Name), l.expression(guard.Cond, "Bool"))
}

func (l *lower) loopTuple(lp *loop, typ bool, suffix string) string {
	var xs []string
	for _, obj := range lp.state {
		if typ {
			xs = append(xs, l.objType(obj))
		} else {
			xs = append(xs, l.local(obj)+suffix)
		}
	}
	if typ {
		return tuple(xs, " × ", "Unit")
	}
	return tuple(xs, ", ", "()")
}

func (l *lower) forStmt(d int, s *ast.ForStmt) {
	if l.inLoop != nil || s.Cond == nil {
		l.fail(s, "unsupported for loop")
	}
	if s.Init != nil {
		l.stmt(d, s.Init)
	}
	// Assignments to locals declared within the body do not escape an iteration.
	lp := &loop{}
	seen := map[types.Object]bool{}
	add := func(obj types.Object) {
		if obj.Pos() < s.Body.Pos() && !seen[obj] {
			lp.state = append(lp.state, obj)
			seen[obj] = true
		}
	}
	find := func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.AssignStmt:
			for _, lhs := range n.Lhs {
				switch lhs := lhs.(type) {
				case *ast.Ident:
					add(l.object(lhs))
				case *ast.SelectorExpr:
					if l.state == nil {
						l.fail(lhs, "mutation outside a patch operation")
					}
					add(l.state)
				}
			}
		case *ast.IncDecStmt:
			add(l.object(n.X.(*ast.Ident)))
		}
		return true
	}
	ast.Inspect(s.Body, find)
	if s.Post != nil {
		ast.Inspect(s.Post, find)
	}
	var fuel string
	var fallback string
	switch l.name {
	case "Syntax.Inst.MatchRunePos":
		if l.loops == 0 {
			fuel = "0x110001" // At most one Unicode SimpleFold orbit plus the exit test.
		} else {
			fuel = "(go_rune.length / 2 + 1)"
		}
		fallback = "(-1)"
	case "Syntax.matchRune":
		fuel, fallback = "(go_re.Rune.length / 2 + 2)", "false"
	case "Syntax.patchList.patch":
		fuel, fallback = "(2 * go_p.Inst.length + 1)", "none"
	case "Regexp.extract":
		fuel, fallback = "(go_name.length + 1)", l.returned(nil)
	default:
		l.fail(s, "no termination bound for loop")
	}
	l.loops++
	stepName := fmt.Sprintf("go_step%d", l.loops)
	retType := l.plainReturn
	if l.option {
		retType = "(Option " + retType + ")"
	}
	l.line(d, "let %s : %s → LoopStep %s %s := fun go_loopState => Id.run do", stepName,
		l.loopTuple(lp, true, ""), l.loopTuple(lp, true, ""), retType)
	if len(lp.state) > 0 {
		l.line(d+1, "let %s := go_loopState", l.loopTuple(lp, false, "_start"))
	}
	for _, obj := range lp.state {
		l.bind(d+1, obj, l.local(obj)+"_start")
	}
	l.inLoop = lp
	l.line(d+1, "if !%s then", l.expression(s.Cond, "Bool"))
	l.line(d+2, "return .stop %s", l.loopTuple(lp, false, ""))
	l.block(d+1, s.Body.List)
	if s.Post != nil {
		l.stmt(d+1, s.Post)
	}
	l.line(d+1, "return .next %s", l.loopTuple(lp, false, ""))
	l.inLoop = nil
	l.line(d, "match runLoop %s %s %s with", fuel, l.loopTuple(lp, false, ""), stepName)
	l.line(d, "| some (.inl %s) =>", l.loopTuple(lp, false, "_end"))
	for _, obj := range lp.state {
		l.line(d+1, "%s := %s_end", l.local(obj), l.local(obj))
	}
	l.line(d, "| some (.inr go_value) => return go_value")
	l.line(d, "| none => return %s", fallback)
}

const prelude = `namespace GoRegexSpec.GoExtract

-- Go runes use signed values, including the VM's -1 sentinel. Indexes are
-- mathematical naturals on the no-panic 64-bit Go slice domain. The scanner
-- projects a valid UTF-8 string and its rune-boundary byte cursors to characters.
-- Its Unicode predicates, and the matcher's SimpleFold, are library parameters.
-- Prog mutation returns the updated Prog explicitly, or none on invalid access
-- or exhaustion. An Inst argument represents a non-nil receiver.

inductive LoopStep (σ α : Type) where
  | next (state : σ)
  | stop (state : σ)
  | ret (result : α)

def runLoop (fuel : Nat) (state : σ) (step : σ → LoopStep σ α) : Option (σ ⊕ α) :=
  match fuel with
  | 0 => none
  | fuel + 1 => match step state with
    | .next state => runLoop fuel state step
    | .stop state => some (.inl state)
    | .ret result => some (.inr result)
`

func typesVersion() string {
	v := runtime.Version()
	major, minor, _ := strings.Cut(v, ".")
	minor, _, _ = strings.Cut(minor, ".")
	return major + "." + minor
}

// simpleFoldChunk bounds each generated list so Lean elaboration stays shallow.
const simpleFoldChunk = 64

// emitSimpleFoldRows emits every nonidentity directed pair (r, unicode.SimpleFold(r))
// for 0 <= r <= unicode.MaxRune, read from the running Go runtime's unicode package.
func emitSimpleFoldRows(e *extractor) {
	var rows []string
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if f := unicode.SimpleFold(r); f != r {
			rows = append(rows, fmt.Sprintf("(%d, %d)", r, f))
		}
	}
	e.line(0, "-- unicode.SimpleFold nonidentity pairs from the %s runtime, unicode.Version %s.", runtime.Version(), unicode.Version)
	emitUnicodeRows(e, "goSimpleFold", "Nat", rows)
}

// Queries the running Go standard library, including its Latin-1 fast paths.
func emitUnicodePredicate(e *extractor, name string, contains func(rune) bool) {
	var rows []string
	for lo := rune(0); lo <= unicode.MaxRune; lo++ {
		if !contains(lo) {
			continue
		}
		hi := lo
		for hi < unicode.MaxRune && contains(hi+1) {
			hi++
		}
		rows = append(rows, fmt.Sprintf("(%d, %d)", lo, hi))
		lo = hi
	}
	e.line(0, "-- Inclusive unicode.%s ranges from the %s runtime, unicode.Version %s.", name, runtime.Version(), unicode.Version)
	emitUnicodeRows(e, "go"+name, "UInt32", rows)
}

func emitUnicodeRows(e *extractor, prefix, prim string, rows []string) {
	e.line(0, "-- %d rows in chunks of at most %d.", len(rows), simpleFoldChunk)
	var names []string
	for start, chunk := 0, 0; start < len(rows); start, chunk = start+simpleFoldChunk, chunk+1 {
		end := min(start+simpleFoldChunk, len(rows))
		name := fmt.Sprintf("%sChunk%d", prefix, chunk)
		names = append(names, name)
		e.line(0, "")
		e.line(0, "private def %s : List (%s × %s) :=", name, prim, prim)
		for i := start; i < end; i += 8 {
			j := min(i+8, end)
			open := "   "
			if i == start {
				open = "  ["
			}
			suffix := ","
			if j == end {
				suffix = "]"
			}
			e.line(0, "%s%s%s", open, strings.Join(rows[i:j], ", "), suffix)
		}
	}
	e.line(0, "")
	e.line(0, "def %sRows : List (%s × %s) :=", prefix, prim, prim)
	for i, name := range names {
		suffix := " ++"
		if i == len(names)-1 {
			suffix = ""
		}
		e.line(0, "  %s%s", name, suffix)
	}
}

func main() {
	defer func() {
		if v := recover(); v != nil {
			fmt.Fprintln(os.Stderr, "go-regex-extract:", v)
			os.Exit(1)
		}
	}()
	version := os.Getenv("GO_REGEX_GO_VERSION")
	if version == "" {
		version = "1.26.11"
	}
	if runtime.Version() != "go"+version || len(os.Args) != 2 {
		panic(fmt.Sprintf("usage with Go %s: go run . $(go env GOROOT)/src/regexp (runtime %s)", version, runtime.Version()))
	}
	root, err := filepath.Abs(os.Args[1])
	must(err)
	e := &extractor{root: root, fset: token.NewFileSet()}
	imp := importer.ForCompiler(e.fset, "source", nil)
	syntax := e.check("regexp/syntax", filepath.Join(root, "syntax"), imp)
	regexp := e.check("regexp", root, imports{imp, syntax.pkg})
	delcs := make(map[string]*lower)
	for _, p := range []packageAST{syntax, regexp} {
		for _, file := range p.files {
			for _, d := range file.Decls {
				if d, ok := d.(*ast.FuncDecl); ok && d.Name.Name != "init" {
					f := p.info.Defs[d.Name].(*types.Func)
					name := functionName(f)
					delcs[name] = &lower{extractor: e, info: p.info, name: name, decl: d, sig: f.Signature(),
						mutable: map[types.Object]bool{}, types: map[types.Object]string{}, borrowed: map[types.Object]borrow{}}
				}
			}
		}
	}
	e.line(0, "-- Generated by go-extract/extract.sh; do not edit.")
	e.line(0, "-- Go %s, GOROOT/src/regexp inputs (SHA-256):", version)
	for _, s := range e.sources {
		e.line(0, "-- %x  %s", s.sum, s.name)
	}
	e.line(0, "")
	e.out.WriteString(prelude)
	e.line(0, "")
	e.structure(syntax, "Inst")
	e.structure(syntax, "Prog")
	e.structure(syntax, "patchList")
	e.structure(syntax, "Regexp", "Op", "Rune")
	for _, name := range kernels {
		l := delcs[name]
		if l == nil {
			panic("missing kernel " + name)
		}
		switch name {
		case "Syntax.Inst.MatchRunePos", "Syntax.Inst.MatchRune":
			l.extra = " (go_simpleFold : Int → Int)"
		case "Regexp.extract":
			l.extra = " (go_isLetter go_isDigit : Char → Bool)"
		}
		l.function()
	}
	emitSimpleFoldRows(e)
	emitUnicodePredicate(e, "IsLetter", unicode.IsLetter)
	emitUnicodePredicate(e, "IsDigit", unicode.IsDigit)
	emitUnicodePredicate(e, "IsLetterOrDigit", func(r rune) bool { return unicode.IsLetter(r) || unicode.IsDigit(r) })
	e.line(0, "end GoRegexSpec.GoExtract")
	_, err = os.Stdout.Write(e.out.Bytes())
	must(err)
}
