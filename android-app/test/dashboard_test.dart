import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:slopd_control/control.dart';
import 'package:slopd_control/dashboard.dart';

void main() {
  Future<_DashboardApi> dashboard(
    WidgetTester tester,
    List<List<String>> tags,
  ) async {
    final fake = _DashboardApi(tags);
    final api = ControlConnection(fake, () async => fake);
    addTearDown(() async {
      await tester.pumpWidget(const SizedBox.shrink());
      await api.close();
      api.dispose();
    });
    await tester.pumpWidget(
      MaterialApp(
        home: Dashboard(api: api, name: 'Test', connection: 'SSH'),
      ),
    );
    await tester.pumpAndSettle();
    return fake;
  }

  final tagFilter = find.byWidgetPredicate(
    (widget) =>
        widget is DropdownButton<String> &&
        widget.items!.any(
          (item) =>
              item.child is Text && (item.child as Text).data == 'All tags',
        ),
  );

  testWidgets('literal all tag can be selected and cleared', (tester) async {
    await dashboard(tester, [
      ['all'],
      ['worker'],
    ]);
    expect(tester.takeException(), isNull);
    expect(find.text('Agents · 2/2'), findsOneWidget);
    await tester.tap(tagFilter);
    await tester.pumpAndSettle();
    await tester.tap(find.text('all').last);
    await tester.pumpAndSettle();
    expect(find.text('Agents · 1/2'), findsOneWidget);
    expect(find.text('Agent 0'), findsOneWidget);
    expect(find.text('Agent 1'), findsNothing);

    await tester.tap(tagFilter);
    await tester.pumpAndSettle();
    await tester.tap(find.text('All tags').last);
    await tester.pumpAndSettle();
    expect(find.text('Agents · 2/2'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });

  testWidgets('removed tag resets filter in the same refresh', (tester) async {
    final fake = await dashboard(tester, [
      ['worker'],
      [],
    ]);
    await tester.tap(tagFilter);
    await tester.pumpAndSettle();
    await tester.tap(find.text('worker').last);
    await tester.pumpAndSettle();
    expect(find.text('Agents · 1/2'), findsOneWidget);

    fake.tags[0] = [];
    await tester.tap(find.byTooltip('Refresh'));
    await tester.pumpAndSettle();
    expect(find.text('Agents · 2/2'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });

  testWidgets('long tag fits narrow dashboard and remains selectable', (
    tester,
  ) async {
    await tester.binding.setSurfaceSize(const Size(360, 720));
    addTearDown(() => tester.binding.setSurfaceSize(null));
    final tag = 'a' * 100;
    await dashboard(tester, [
      [tag],
      [],
    ]);
    expect(tester.takeException(), isNull);
    await tester.tap(tagFilter);
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);
    await tester.tap(find.text(tag).last);
    await tester.pumpAndSettle();
    expect(find.text('Agents · 1/2'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });

  testWidgets('restore remains usable with landscape keyboard', (tester) async {
    await tester.binding.setSurfaceSize(const Size(760, 360));
    addTearDown(() => tester.binding.setSurfaceSize(null));
    final fake = await dashboard(tester, []);
    await tester.tap(find.byType(PopupMenuButton<String>).first);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Restore checkpoint'));
    await tester.pumpAndSettle();
    final field = find.widgetWithText(
      TextField,
      'Additional tags (one per line)',
    );
    await tester.enterText(field, 'worker\nall\nworker');
    tester.view.viewInsets = const FakeViewPadding(bottom: 180);
    addTearDown(tester.view.resetViewInsets);
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);
    await tester.tap(find.widgetWithText(FilledButton, 'Restore'));
    await tester.pumpAndSettle();
    expect(
      fake.commands,
      contains(equals(['restore', '--tag', 'worker', '--tag', 'all'])),
    );
    expect(tester.takeException(), isNull);
  });
}

class _DashboardApi implements ControlApi {
  _DashboardApi(this.tags);

  final List<List<String>> tags;
  final commands = <List<String>>[];

  @override
  Future<CommandResult> command(
    List<String> arguments, {
    Duration timeout = const Duration(seconds: 45),
  }) async {
    commands.add(arguments);
    final Object result = switch (arguments.first) {
      'ps' => [
        for (var i = 0; i < tags.length; i++)
          {
            'pane_id': '%$i',
            'pane_title': 'Agent $i',
            'state': 'ready',
            'tags': tags[i],
          },
      ],
      'status' => {'uptime_secs': 10, 'config_generation': 1},
      'info' => {'version': 'test', 'capabilities': <String>[]},
      _ => {},
    };
    return CommandResult(jsonEncode(result), '', 0);
  }

  @override
  Future<CommandStream> openStream(List<String> arguments) =>
      throw UnimplementedError();

  @override
  Future<void> close() async {}
}
